#!/usr/bin/env python3
"""The `quota` sidebar panel in the real client, with stand-in CLIs.

The local machine's stubs report `5h 31%` on plan `max`, the fake remote
`mini`'s report `5h 77%` on plan `pro`. The header names the machine, so a frame
that pairs one machine's name with the other's plan or percent is a failure
wherever it is seen: `watch` checks every settled frame on the way to a
condition, not the last one alone.

local        the panel names `local` and shows its plan, percents, bars and
             times.
tab_switch   the foreground moves to a tab of `mini` and back.
view_cells   the same by moving the focus between two cells of a View, with the
             foreground on `local` throughout. Then with mini's server stopped:
             its cached report normally comes so fast that it would hide local
             numbers shown under mini's name.
hidden       no CLI runs while the sidebar is hidden, one does when it is shown,
             and hiding it unsubscribes.
lost         the remote drops while its cell is focused: `not connected` and no
             number; its numbers come back after a reconnect.
narrow       a 16-column sidebar drops the time left and keeps the percent.
overflow     a short terminal shows how many lines are hidden, and `j`/`G`
             scroll.
refresh_key  `r` in the panel fetches new numbers.
reload       a config reload keeps the panel filled.
expired      a window past its reset loses its percent with no input at all.

Run from the repo root:  python3 tests/pty/sidebar_quota.py [case ...]
"""
import os
import signal
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "frame"))
from pty_harness import BIN, Tui  # noqa: E402
from harness import Server  # noqa: E402
from quota_stubs import SYSTEM_PATH, Stubs, claude_reply, codex_reply, programs_run  # noqa: E402
from rundirs import kill_relays, relay_pids, run_dir  # noqa: E402
from view_goto_tab import focus_cell, make_session, make_view, switcher_selected, VIEW  # noqa: E402

COLS, ROWS, WIDTH = 120, 30, 34
BAR = "\u2586"
# The default theme's `sidebar_dim_fg`, which draws a bar's empty cells.
DIM = "6c7086"
DAY = 86400
LOCAL = dict(plan="max", percent="31%")
MINI = dict(plan="pro", percent="77%")
MACHINES = {"local": LOCAL, "mini": MINI}
REMOTE = """
[remotes.mini]
ssh = "whatever"
remux_path = "remux"
auto_connect = true

[keybindings.command]
"C" = "RemoteConnect mini"
"""
fails = []


def check(ok, label, t=None):
    print(("  PASS  " if ok else "  FAIL  ") + label)
    if not ok:
        fails.append(label)
        if t:
            t.dump(label)
    return ok


def config(size=WIDTH, visible=True, extra=""):
    # The panel is on the right, so that the first column of a View is reached
    # from the second with Alt+h and no sidebar is in the way.
    return (f'{extra}\n[[sidebar]]\nedge = "right"\nsize = {size}\nvisible = {str(visible).lower()}\n\n'
            '  [[sidebar.panel]]\n  plugin = "quota"\n')


class Rig:
    def __init__(self, label, remote=False, cols=COLS, rows=ROWS, limits=None, **cfg):
        self.label, self.width, self.remote = label, cfg.get("size", WIDTH), None
        stubs = run_dir(f"rmx-quota/{label}-stubs")
        self.stubs = Stubs(stubs, f"{stubs}/home")
        if limits:
            self.stubs.reply("claude", claude_reply(limits))
        path = f"{self.stubs.bin}:{SYSTEM_PATH}"
        if remote:
            path = f"{self.start_remote(label)}:{path}"
            cfg["extra"] = REMOTE
        self.t = Tui(run_dir(f"rmx-quota/{label}"), cols=cols, rows=rows, own_server=True,
                     config=config(**cfg), extra_env={"PATH": path, "HOME": self.stubs.home})
        self.t.start()

    def start_remote(self, label):
        """The fake remote, with its own stubs. Returns the directory of the
        `ssh` shim."""
        root = run_dir(f"rmx-quota-r/{label}-stubs")
        self.remote_stubs = Stubs(root, f"{root}/home")
        self.remote_stubs.reply("claude", claude_reply([("session", 77, 5 * 3600)], plan="pro"))
        self.remote_stubs.reply("codex", codex_reply((77, 10080, 2 * DAY), plan="pro"))
        saved = {k: os.environ.get(k) for k in ("PATH", "HOME")}
        os.environ.update(PATH=f"{self.remote_stubs.bin}:{SYSTEM_PATH}", HOME=self.remote_stubs.home)
        try:
            self.remote = Server(run_dir(f"rmx-quota-r/{label}")).start()
        finally:
            os.environ.update({k: v for k, v in saved.items() if v is not None})
        self.remote_pane = make_session(self.remote.rundir, "rem")["tabs"][0]["panes"][0]["id"]
        os.makedirs(f"{root}/ssh-bin")
        self.shim = f"{root}/ssh-bin/ssh"
        self.set_shim(up=True)
        return f"{root}/ssh-bin"

    def set_shim(self, up):
        r = self.remote.rundir
        body = (f"export XDG_RUNTIME_DIR={r}/run XDG_STATE_HOME={r}/state XDG_DATA_HOME={r}/data "
                f"XDG_CONFIG_HOME={r}/config\necho $$ >> {relay_pids()}\nexec {BIN} relay\n"
                if up else "exit 1\n")
        with open(f"{self.shim}.new", "w") as f:
            f.write("#!/bin/sh\n" + body)
        os.chmod(f"{self.shim}.new", 0o755)
        os.rename(f"{self.shim}.new", self.shim)

    def panel(self):
        """The panel's rows, without the sidebar's frame."""
        return [r[-self.width:].strip("\u2502 ") for r in self.t.cell_rows()[:-1]]

    def bar(self, label):
        """The (filled, empty) cells of the bar on the panel row that starts with
        `label`, told apart by colour because both are drawn with one glyph."""
        s = self.t.screen
        for y, row in enumerate(self.panel()):
            if row.startswith(label):
                cells = [s.buffer[y][x] for x in range(s.columns - self.width, s.columns)]
                bar = [c.fg for c in cells if c.data == BAR]
                return sum(fg != DIM for fg in bar), sum(fg == DIM for fg in bar)
        return None

    def settle(self):
        """Read what the client writes until it pauses, so that a frame split
        over two reads is never judged."""
        before = -1
        end = time.time() + 3
        while len(self.t.raw) != before and time.time() < end:
            before = len(self.t.raw)
            self.t.pump(0.1)
        return self.panel()

    def mismatch(self, rows):
        text = "\n".join(rows)
        shown = next((m for m in MACHINES if f"quota \u00b7 {m}" in text), None)
        return [(shown, v) for m, values in MACHINES.items() if m != shown
                for v in values.values() if v in text]

    def watch(self, cond, label, timeout=12.0):
        """Wait until `cond(panel rows)`. Every frame on the way must pair a
        machine with its own numbers."""
        end, bad = time.time() + timeout, []
        while True:
            rows = self.settle()
            bad += self.mismatch(rows)
            if cond(rows) or time.time() > end:
                break
        check(not bad, f"{self.label}: {label}: no frame shows another machine's numbers ({bad[:2]})", self.t)
        return check(cond(rows), f"{self.label}: {label}", self.t)

    def shows(self, machine, label):
        want = MACHINES[machine]
        return self.watch(lambda rows: f"quota \u00b7 {machine}" in "\n".join(rows)
                          and any("Claude" in r and want["plan"] in r for r in rows)
                          and any("5h" in r and want["percent"] in r for r in rows), label)

    def focus_panel(self):
        self.t.send(b"\x1bl", 0.6)

    def finish(self):
        check(self.t.alive(), f"{self.label}: the client is alive")
        log = self.t.log("server")
        logs = self.t.log("client") + log + (self.remote.log() if self.remote else "")
        check("panicked at" not in logs, f"{self.label}: no panic in any log")
        root = os.path.dirname(run_dir("rmx-quota"))
        ran = programs_run(log) + (programs_run(self.remote.log()) if self.remote else [])
        check(bool(ran) and all(p.startswith(f"{root}/") for p in ran), f"{self.label}: only stubs were run ({ran})")
        self.t.kill()
        if self.remote:
            self.remote.stop()


def switch_session(t, name):
    t.send(b"\x1bs", 1.0)
    for _ in range(20):
        row = switcher_selected(t)
        if row is not None and name in row:
            t.send(b"\r", 0.1)
            return
        t.send(b"j", 0.2)
    t.dump("switcher")
    raise SystemExit(f"ABORT: no row for {name} in the switcher")


def case_local():
    rig = Rig("local")
    rig.shows("local", "the panel fills")
    rows = rig.panel()
    week = next(r for r in rows if r.startswith("week"))
    filled, empty = rig.bar("week")
    check("92%" in week and week.endswith("3d") and filled >= 3 and empty == 1,
          f"local: the week's bar and time ({week!r}, {filled} filled, {empty} empty)", rig.t)
    filled, empty = rig.bar("5h")
    check(filled >= 1 and empty > filled, f"local: the 5h bar is under half full ({filled} filled, {empty} empty)", rig.t)
    codex = next(i for i, r in enumerate(rows) if r.startswith("Codex"))
    check(rows[codex].endswith("free") and "0%" in rows[codex + 1] and rig.bar("30d") == (0, rows[codex + 1].count(BAR)),
          f"local: an unused window has an empty bar ({rows[codex:codex + 2]}, {rig.bar('30d')})", rig.t)
    check(rig.stubs.calls("claude") == 1, "local: one run")
    rig.finish()


def home_session(t):
    """The client's own session, from the status bar's first word."""
    return next(s["name"] for s in _sessions(t.rundir))


def _sessions(rundir):
    from view_goto_tab import Wire
    w = Wire(rundir)
    try:
        return w.sessions()
    finally:
        w.close()


def case_tab_switch():
    rig = Rig("tab_switch", remote=True)
    home = home_session(rig.t)
    rig.shows("local", "fixture: starts on local")
    for turn in (1, 2):
        switch_session(rig.t, "rem")
        rig.shows("mini", f"turn {turn}: a tab of mini shows mini")
        switch_session(rig.t, home)
        rig.shows("local", f"turn {turn}: back on local")
    check(rig.remote_stubs.calls("claude") == 1, "tab_switch: mini ran its CLI once, so the second visit was cached")
    rig.finish()


def view_rig(label):
    rig = Rig(label, remote=True)
    rig.shows("local", "fixture: starts on local")
    pane = _sessions(rig.t.rundir)[0]["tabs"][0]["panes"][0]["id"]
    vid, cells = make_view(rig.t.rundir, [["Local", pane], [{"Remote": "mini"}, rig.remote_pane]])
    focus_cell(rig.t.rundir, vid, cells[0])
    switch_session(rig.t, VIEW)
    end = time.time() + 10
    while VIEW not in rig.t.cell_rows()[-1]:
        if time.time() > end:
            rig.t.dump("view")
            raise SystemExit("ABORT: the view never came up")
        rig.t.pump(0.1)
    return rig


def case_view_cells():
    rig = view_rig("view_cells")
    rig.shows("local", "the local cell is focused")
    for turn in (1, 2):
        rig.t.send(b"\x1bl", 0.1)
        rig.shows("mini", f"turn {turn}: mini's cell shows mini")
        rig.t.send(b"\x1bh", 0.1)
        rig.shows("local", f"turn {turn}: back on the local cell")
    rig.remote.proc.send_signal(signal.SIGSTOP)
    try:
        rig.t.send(b"\x1bl", 0.1)
        rig.shows("mini", "mini's server is stopped: its numbers come from the panel")
    finally:
        rig.remote.proc.send_signal(signal.SIGCONT)
    check(VIEW in rig.t.cell_rows()[-1], "view_cells: the View is still up")
    rig.finish()


def case_lost():
    rig = view_rig("lost")
    rig.t.send(b"\x1bl", 0.1)
    rig.shows("mini", "fixture: mini's cell shows mini")
    rig.set_shim(up=False)
    kill_relays(within=rig.remote.rundir)
    rig.watch(lambda rows: "not connected" in rows and "quota \u00b7 mini" in rows
              and not any("%" in r or BAR in r for r in rows), "the dropped remote reads `not connected`")
    rig.set_shim(up=True)
    rig.t.prefix(b"C", 1.0)
    rig.t.send(b"\x1b", 0.5)
    rig.shows("mini", "its numbers are back after the reconnect")
    rig.finish()


def case_hidden():
    rig = Rig("hidden", visible=False)
    rig.t.pump(2.5)
    # The one line is from the pane's own login shell.
    check(rig.stubs.read("calls") == "shell\n", f"hidden: nothing ran while hidden ({rig.stubs.read('calls')!r})")
    rig.t.prefix(b"bl")
    rig.shows("local", "shown, it fills")
    check(rig.stubs.calls("claude") == 1, "hidden: one run once shown")
    check("UnsubscribeQuota" not in rig.t.log("server"), "hidden: fixture: still subscribed")
    rig.t.prefix(b"bl", 1.0)
    if any("quota" in r for r in rig.panel()):
        # The first press on a visible sidebar may only focus it.
        rig.t.prefix(b"bl", 1.0)
    check(not any("quota" in r for r in rig.panel()), "hidden: hidden again", rig.t)
    check("UnsubscribeQuota" in rig.t.log("server"), "hidden: hiding it unsubscribes")
    rig.finish()


def case_narrow():
    rig = Rig("narrow", size=16)
    rig.watch(lambda rows: any(r.startswith("5h") and "31%" in r for r in rows), "the percent is shown")
    rows = [r for r in rig.panel() if "%" in r]
    check(len(rows) == 3 and all(r.endswith("%") for r in rows), f"narrow: no time left ({rows})", rig.t)
    rig.finish()


def case_overflow():
    rig = Rig("overflow", rows=9)
    rig.watch(lambda rows: any("\u2193" in r and "more" in r for r in rows), "lines below are counted")
    rig.focus_panel()
    rig.t.send(b"j")
    rows = rig.settle()
    check(any("\u2191 1" in r for r in rows) and not any(r.startswith("Claude") for r in rows),
          f"overflow: j scrolls one line ({rows})", rig.t)
    rig.t.send(b"G")
    rows = rig.settle()
    # The sidebar's collapse chip covers the label of its last row.
    check(any("0%" in r and r.endswith("21d") for r in rows) and not any("\u2193" in r for r in rows),
          f"overflow: G shows the last line ({rows})", rig.t)
    rig.finish()


def case_refresh_key():
    rig = Rig("refresh_key")
    started = time.time()
    rig.shows("local", "the panel fills")
    rig.stubs.reply("claude", claude_reply([("session", 55, 7800)]))
    rig.focus_panel()
    rig.t.pump(max(0.0, started + 12 - time.time()))
    check(any("31%" in r for r in rig.panel()), "refresh_key: fixture: the old number stays until asked")
    rig.t.send(b"r", 0.1)
    rig.watch(lambda rows: any("5h" in r and "55%" in r for r in rows), "r brings the new number")
    rig.finish()


def case_reload():
    rig = Rig("reload")
    rig.shows("local", "the panel fills")
    rig.width = WIDTH + 8
    path = f"{rig.t.rundir}/config/remux/config.toml"
    with open(path, "w") as f:
        f.write(config(size=rig.width))
    # Only the rebuilt sidebar is this wide.
    rig.watch(lambda rows: rig.t.cell_rows()[1][-rig.width] == "\u2502"
              and any("5h" in r and "31%" in r for r in rows)
              and any("quota \u00b7 local" in r for r in rows), "the rebuilt panel is filled")
    check(rig.stubs.calls("claude") == 1, "reload: from the server's last report")
    rig.finish()


def case_expired():
    rig = Rig("expired", limits=[("session", 31, 9), ("weekly_all", 92, 3 * DAY)])
    rig.shows("local", "the percent is shown")
    rig.watch(lambda rows: any(r.startswith("5h") and r.endswith("reset") and "%" not in r for r in rows)
              and rig.bar("5h")[0] == 0, "the percent goes at the reset", timeout=20)
    check(any("92%" in r for r in rig.panel()), "expired: the other window stays")
    check(rig.stubs.calls("claude") == 1, "expired: with no new fetch")
    rig.finish()


CASES = {k[5:]: v for k, v in list(globals().items()) if k.startswith("case_")}


def main():
    wanted = sys.argv[1:] or list(CASES)
    unknown = set(wanted) - set(CASES)
    if unknown:
        raise SystemExit(f"unknown cases: {sorted(unknown)}")
    for name in wanted:
        print(f"== {name}")
        CASES[name]()
    print(f"\n{len(fails)} FAILED" if fails else "\nALL PASS")
    for f in fails:
        print("  " + f)
    sys.exit(1 if fails else 0)


if __name__ == "__main__":
    main()
