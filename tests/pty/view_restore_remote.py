#!/usr/bin/env python3
"""A restored View's REMOTE cells are checked by the client against the remote.

The local server never talks to a remote, so a restore marks every remote cell
`Unverified` and a real client decides: it asks a connected remote for its
session tree, dials an idle one once, and calls an unreachable one's cells gone.
It sends the verdict to the local server, which applies the first one per cell.

Every case runs a fake remote (a second throwaway server reached through an
`ssh` shim that execs the real `remux relay`), restarts the LOCAL server with
`remux stop` and a relaunch on the same dirs, and first asserts the PRE-state
from a frame client connected before any real client: the restored View is
listed with its remote cells `Unverified`. Results are read from a frame
client's `ViewList` on the local server and from `state.json`, never from the
screen, except the streaming and switcher checks. Every case keeps a control
View of local cells only, which must survive.

present          remote panes in the active tab, in a background tab and hidden
                 in a stack are all kept, their markers clear, and the real
                 client's View shows a marker the remote pane assembled.
gone             a remote pane closed before the local restart is dropped; the
                 View's local cell and its live remote cell stay.
unreachable      the shim refuses the dial: the remote cells are dropped, the
                 local cell stays.
lazy             a remote that is not `auto_connect` is dialled by verification
                 alone, with no View displayed, and its cell is kept.
all_gone         a View of remote cells only, all gone: no View in `ViewList` or
                 `state.json`, and the switcher never listed it. The dial is
                 slowed so the switcher is read before any verdict, in the same
                 screen read that shows the control View's name.
two_clients      two real clients at once end on one consistent `ViewList`; each
                 View gets exactly one applied verdict; both are alive.
remote_dormant   the remote runs `automatic_restore = false`: the cell becomes
                 `Dormant`, then live after the remote resurrects its session and
                 the client next reads the remote's tree.
remote_reset     the real client composes the View over a remote pane, so it
                 records the remote's `state_id` as the cell's origin. The
                 remote's data dir is then wiped and the remote restarted, so
                 a NEW pane holds the old pane id (asserted). After the local
                 restart the cell is dropped, and keys typed into the View never
                 reach that pane.

Run from the repo root:  python3 tests/pty/view_restore_remote.py [case ...]
"""
import json
import os
import shutil
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from pty_harness import BIN, Tui, sm_open  # noqa: E402
from harness import Client, Server, name_of  # noqa: E402
from rundirs import relay_pids, run_dir  # noqa: E402

RUN = os.environ.get("RMX_RUNDIR") or run_dir("rmx-vrrem")
GENERAL = """
[general]
save_sessions = true
automatic_restore = {restore}
"""
REMOTE = """
[remotes.mini]
ssh = "whatever"
remux_path = "remux"
auto_connect = {auto}
"""
MARK = "RMT:beta"
TYPED_MARK = "printf 'RMT:%s\\n' beta\n"

fails = []


def check(cond, label):
    print(("PASS  " if cond else "FAIL  ") + label)
    if not cond:
        fails.append(label)


# --- servers -----------------------------------------------------------------

class Pair:
    """A local server L, a fake remote R and the `ssh` shim that reaches R."""

    def __init__(self, case, auto=True, shim="ok", remote_restore=True):
        self.dir = f"{RUN}/{case}"
        self.r = Server(f"{self.dir}/r").start(
            config=GENERAL.format(restore="true" if remote_restore else "false"))
        self.l = Server(f"{self.dir}/l").start(
            config=GENERAL.format(restore="true") + REMOTE.format(auto="true" if auto else "false"))
        self.bindir = f"{self.dir}/bin"
        os.makedirs(self.bindir, exist_ok=True)
        self.write_shim(shim)
        self.tuis = []

    def write_shim(self, kind):
        env = self.r.env
        if kind == "fail":
            body = "#!/bin/sh\necho 'ssh: connect to host mini: No route to host' >&2\nexit 255\n"
        else:
            body = (
                "#!/bin/sh\n"
                + "".join(f"export {k}={env[k]}\n" for k in
                          ("XDG_RUNTIME_DIR", "XDG_STATE_HOME", "XDG_DATA_HOME",
                           "XDG_CONFIG_HOME", "HOME"))
                + ("sleep 4\n" if kind == "slow" else "")
                + f"echo $$ >> {relay_pids()}\n"
                + f"exec {BIN} relay\n"
            )
        path = f"{self.bindir}/ssh"
        with open(path, "w") as f:
            f.write(body)
        os.chmod(path, 0o755)

    def client(self):
        env = {**self.l.env, "PATH": f"{self.bindir}:" + os.environ.get("PATH", ""),
               "REMUX_ALLOW_NESTED": "1"}
        t = Tui(self.l.rundir, cols=110, rows=34)
        t.attach(env)
        self.tuis.append(t)
        return t

    def logs(self):
        out = ""
        for srv in (self.l, self.r):
            for which in ("server", "client", "relay"):
                p = f"{srv.rundir}/state/remux/{which}.log"
                if os.path.exists(p):
                    out += open(p, errors="replace").read()
        return out

    def close(self):
        for t in self.tuis:
            try:
                t.child.terminate(force=True)
            except Exception:
                pass
        self.l.kill()
        self.r.kill()


def frame(srv):
    c = Client(srv.sock)
    c.hello()
    c.drain(0.4)
    return c


def run(srv, *msgs, t=0.6):
    c = frame(srv)
    for m in msgs:
        c.send(m)
    out = c.drain(t)
    c.close()
    return out


def tree_sessions(srv):
    for m in run(srv, "ListSessionTree", t=0.8):
        if name_of(m) == "SessionTree":
            tree = m["SessionTree"]
            return {s["name"]: s for s in tree["unfiled"] + [x for f in tree["folders"] for x in f["sessions"]]}
    return {}


def tab_panes(session):
    return [[p["id"] for p in tab["panes"]] for tab in session["tabs"]]


def session(srv, name, splits=0):
    run(srv, {"CreateSession": {"name": name, "folder": None}},
        {"Attach": {"session_name": name}}, {"Resize": {"cols": 100, "rows": 30}},
        *([{"Command": "PaneSplitVertical"}] * splits), "Detach", t=1.0)
    return tab_panes(tree_sessions(srv)[name])


def type_into(srv, pane, text):
    run(srv, {"InputToPane": {"pane_id": pane, "data": list(text.encode())}}, t=0.6)


def make_views(srv, local, specs):
    """`specs`: [(name, [cells])]; a cell is ("L", pane) or ("R", pane).
    Returns the view ids. The local session `main` holds `local` panes."""
    c = frame(srv)
    ids = []
    for name, cells in specs:
        c.send({"ViewCreate": {"name": name}})
        vid = next(m["ViewCreated"]["id"] for m in c.drain(0.8) if name_of(m) == "ViewCreated")
        wire = [["Local", p] if k == "L" else [{"Remote": "mini"}, p] for k, p in cells]
        c.send({"ViewAddCells": {"id": vid, "cells": wire}})
        c.drain(0.5)
        ids.append(vid)
    c.close()
    return ids


def view_list(srv):
    c = Client(srv.sock)
    msgs = [c.hello()] + c.drain(0.6)
    c.close()
    for m in msgs:
        if name_of(m) == "ViewList":
            return m["ViewList"]["views"]
    return None


def find(views, vid):
    return next((v for v in views or [] if v["id"] == vid), None)


def cells_of(views, vid):
    v = find(views, vid)
    return None if v is None else [(x["conn"], x["pane_id"], x.get("pending")) for x in v["cells"]]


def saved_views(srv):
    try:
        with open(f"{srv.rundir}/data/remux/state.json") as f:
            st = json.load(f)
    except (OSError, ValueError):
        return None
    return {v["id"]: [(c["conn"], c["pane_id"]) for c in v["cells"]] for v in st["state"]["views"]}


def unresolved(views):
    return any(c.get("pending") == "Unverified" for v in views or [] for c in v["cells"])


def wait_until(pred, secs=12.0):
    end = time.time() + secs
    while time.time() < end:
        if pred():
            return True
        time.sleep(0.4)
    return pred()


def pump_all(p, t):
    for x in p.tuis:
        x.pump(t / max(1, len(p.tuis)))


def wait_resolved(p, secs=12.0):
    last = [None]

    def done():
        pump_all(p, 0.3)
        last[0] = view_list(p.l)
        return last[0] is not None and not unresolved(last[0])
    ok = wait_until(done, secs)
    return ok, last[0]


R = {"Remote": "mini"}


def pre_state(p, vid, label, remote_panes):
    views = view_list(p.l)
    got = cells_of(views, vid) or []
    rem = [(c, pane, pend) for c, pane, pend in got if c == R]
    check(sorted(x[1] for x in rem) == sorted(remote_panes)
          and all(x[2] == "Unverified" for x in rem),
          f"{label}: pre-state lists the remote cells Unverified ({got})")
    loc = [x for x in got if x[0] == "Local"]
    check(all(x[2] is None for x in loc), f"{label}: pre-state local cells are not pending ({loc})")


def no_panic(p, label):
    check("panicked at" not in p.logs(), f"{label}: no panic in any log")


def screen_has(t, needle):
    return any(needle in r for r in t.cell_rows())


def enter_view(t, name):
    """Enter View `name` from the switcher, trying each row above the start."""
    for ups in range(1, 6):
        t.send(b"\x1bs", 0.8)
        for _ in range(ups):
            t.send("k", 0.2)
        t.send("\r", 1.2)
        if name in t.cell_rows()[-1]:
            return True
        if "[NORMAL]" in t.cell_rows()[-1] and "│" in t.cell_rows()[-1]:
            t.prefix(b"wq", 0.8)
    return False


# --- cases -------------------------------------------------------------------

def remote_layout(r):
    """Session `rbox` on R: tab 1 holds pane A; tab 2 (active) holds B and C,
    with C stacked into B's slot, so B is hidden in the stack. Returns
    (A, B, C), the background-tab pane, the hidden stacked pane and the active
    pane on screen."""
    run(r, {"CreateSession": {"name": "rbox", "folder": None}},
        {"Attach": {"session_name": "rbox"}}, {"Resize": {"cols": 100, "rows": 30}},
        {"Command": "TabNew"}, {"Command": "PaneSplitVertical"},
        {"Command": "PaneStackIntoLeft"}, "Detach", t=1.2)
    tabs = tab_panes(tree_sessions(r)["rbox"])
    return tabs


def present():
    label = "present"
    p = Pair(label)
    try:
        tabs = remote_layout(p.r)
        check(len(tabs) == 2 and len(tabs[0]) == 1 and len(tabs[1]) == 2,
              f"{label}: remote has a background tab and a stacked tab ({tabs})")
        a, (b, c) = tabs[0][0], tabs[1]
        type_into(p.r, c, TYPED_MARK)
        local = session(p.l, "main")
        mixed, ctl = make_views(p.l, local, [("Mixed", [("L", local[0][0]), ("R", a), ("R", b), ("R", c)]),
                                            ("Ctl", [("L", local[0][0])])])
        p.l.restart()
        pre_state(p, mixed, label, [a, b, c])
        t = p.client()
        ok, views = wait_resolved(p)
        check(ok, f"{label}: every remote cell was resolved ({cells_of(views, mixed)})")
        check(cells_of(views, mixed) == [("Local", local[0][0], None), (R, a, None), (R, b, None), (R, c, None)],
              f"{label}: background-tab, stacked and active panes all kept live ({cells_of(views, mixed)})")
        check(find(views, ctl) is not None, f"{label}: the control View survived")
        entered = enter_view(t, "Mixed")
        check(entered, f"{label}: the real client entered the View")
        # The status bar is read in the same pass as the marker: the switcher
        # also lists the remote's sessions, and attaching `rbox` itself would
        # show the marker with no View on screen.
        streamed = entered and wait_until(
            lambda: (t.pump(0.3), screen_has(t, MARK) and "Mixed" in t.cell_rows()[-1])[1], 8.0)
        check(streamed, f"{label}: the View shows the marker the remote pane assembled")
        if not streamed:
            t.dump("present")
        check(not screen_has(t, "checking mini"), f"{label}: no cell still says checking")
        check(t.alive(), f"{label}: the client is alive")
        no_panic(p, label)
    finally:
        p.close()


def gone():
    label = "gone"
    p = Pair(label)
    try:
        rp = session(p.r, "rbox", splits=1)[0]
        dead, alive = rp
        local = session(p.l, "main")
        mixed, ctl = make_views(p.l, local, [("Mixed", [("L", local[0][0]), ("R", dead), ("R", alive)]),
                                            ("Ctl", [("L", local[0][0])])])
        type_into(p.r, dead, "exit\n")
        check(wait_until(lambda: dead not in sum(tab_panes(tree_sessions(p.r)["rbox"]), [])),
              f"{label}: the remote pane {dead} exited")
        p.l.restart()
        pre_state(p, mixed, label, [dead, alive])
        p.client()
        ok, views = wait_resolved(p)
        check(ok and cells_of(views, mixed) == [("Local", local[0][0], None), (R, alive, None)],
              f"{label}: the dead remote cell is dropped, the rest kept ({cells_of(views, mixed)})")
        check(wait_until(lambda: (saved_views(p.l) or {}).get(mixed) == [("Local", local[0][0]), (R, alive)]),
              f"{label}: state.json agrees ({saved_views(p.l)})")
        check(find(views, ctl) is not None, f"{label}: the control View survived")
        no_panic(p, label)
    finally:
        p.close()


def unreachable():
    label = "unreachable"
    p = Pair(label, auto=False, shim="fail")
    try:
        rp = session(p.r, "rbox", splits=1)[0]
        local = session(p.l, "main")
        mixed, ctl = make_views(p.l, local, [("Mixed", [("L", local[0][0]), ("R", rp[0]), ("R", rp[1])]),
                                            ("Ctl", [("L", local[0][0])])])
        p.l.restart()
        pre_state(p, mixed, label, rp)
        p.client()
        ok, views = wait_resolved(p)
        check(ok and cells_of(views, mixed) == [("Local", local[0][0], None)],
              f"{label}: the remote cells are dropped, the local cell stays ({cells_of(views, mixed)})")
        check(wait_until(lambda: (saved_views(p.l) or {}).get(mixed) == [("Local", local[0][0])]),
              f"{label}: state.json agrees ({saved_views(p.l)})")
        check(find(views, ctl) is not None, f"{label}: the control View survived")
        check("view verify: remote 'mini' is unreachable" in p.logs(),
              f"{label}: client.log names the unreachable remote")
        no_panic(p, label)
    finally:
        p.close()


def lazy():
    label = "lazy"
    p = Pair(label, auto=False)
    try:
        rp = session(p.r, "rbox")[0]
        local = session(p.l, "main")
        mixed, ctl = make_views(p.l, local, [("Mixed", [("L", local[0][0]), ("R", rp[0])]),
                                            ("Ctl", [("L", local[0][0])])])
        p.l.restart()
        pre_state(p, mixed, label, rp)
        t = p.client()
        ok, views = wait_resolved(p)
        check(ok and cells_of(views, mixed) == [("Local", local[0][0], None), (R, rp[0], None)],
              f"{label}: the remote cell is kept live ({cells_of(views, mixed)})")
        check("view verify: dialling remote 'mini'" in p.logs(),
              f"{label}: verification dialled the remote itself")
        check("Mixed" not in t.cell_rows()[-1], f"{label}: with no View displayed")
        check(find(views, ctl) is not None, f"{label}: the control View survived")
        no_panic(p, label)
    finally:
        p.close()


def all_gone():
    label = "all_gone"
    p = Pair(label, auto=False, shim="slow")
    try:
        rp = session(p.r, "rbox", splits=1)[0]
        session(p.r, "keep")
        local = session(p.l, "main")
        doomed, ctl = make_views(p.l, local, [("Doomed", [("R", rp[0]), ("R", rp[1])]),
                                             ("Ctl", [("L", local[0][0])])])
        run(p.r, {"KillSession": {"name": "rbox"}}, t=0.8)
        check(wait_until(lambda: "rbox" not in tree_sessions(p.r)), f"{label}: the remote panes are gone")
        p.l.restart()
        pre_state(p, doomed, label, rp)
        t = p.client()
        t.send(b"\x1bs", 0.8)
        rows = t.cell_rows()
        check(any("Ctl" in r for r in rows) and not any("Doomed" in r for r in rows),
              f"{label}: before any verdict the switcher lists Ctl and not Doomed")
        check(unresolved(view_list(p.l)), f"{label}: and that read came before the verdict")
        if not any("Ctl" in r for r in rows):
            t.dump("switcher")
        t.send(b"\x1b", 0.4)
        ok, views = wait_resolved(p, secs=15.0)
        check(ok and find(views, doomed) is None, f"{label}: the View is gone from ViewList ({views})")
        check(wait_until(lambda: doomed not in (saved_views(p.l) or {doomed: 1})),
              f"{label}: and from state.json ({saved_views(p.l)})")
        check(find(views, ctl) is not None, f"{label}: the control View survived")
        t.send(b"\x1bs", 0.8)
        rows = t.cell_rows()
        check(any("Ctl" in r for r in rows) and not any("Doomed" in r for r in rows),
              f"{label}: after the verdict the switcher still lists Ctl and not Doomed")
        t.send(b"\x1b", 0.4)
        no_panic(p, label)
    finally:
        p.close()


def two_clients():
    label = "two_clients"
    p = Pair(label)
    try:
        rp = session(p.r, "rbox", splits=1)[0]
        dead, alive = rp
        local = session(p.l, "main")
        mixed, ctl, rem = make_views(p.l, local, [
            ("Mixed", [("L", local[0][0]), ("R", dead), ("R", alive)]),
            ("Ctl", [("L", local[0][0])]),
            ("RemoteOnly", [("R", alive)])])
        type_into(p.r, dead, "exit\n")
        wait_until(lambda: dead not in sum(tab_panes(tree_sessions(p.r)["rbox"]), []))
        p.l.restart()
        pre_state(p, mixed, label, rp)
        a = p.client()
        b = p.client()
        ok, views = wait_resolved(p)
        time.sleep(1.0)
        pump_all(p, 1.0)
        views = view_list(p.l)
        check(ok and cells_of(views, mixed) == [("Local", local[0][0], None), (R, alive, None)],
              f"{label}: one consistent result for Mixed ({cells_of(views, mixed)})")
        check(cells_of(views, rem) == [(R, alive, None)], f"{label}: and RemoteOnly ({cells_of(views, rem)})")
        log = open(f"{p.l.rundir}/state/remux/server.log", errors="replace").read()
        for vid in (mixed, rem):
            n = log.count(f"view restore: verdict on view {vid}:")
            check(n == 1, f"{label}: view {vid} got exactly one applied verdict ({n})")
        check(find(views, ctl) is not None, f"{label}: the control View survived")
        check(a.alive() and b.alive(), f"{label}: both clients are alive")
        no_panic(p, label)
    finally:
        p.close()


def remote_dormant():
    label = "remote_dormant"
    p = Pair(label, remote_restore=False)
    try:
        rp = session(p.r, "rbox")[0]
        session(p.r, "other")
        local = session(p.l, "main")
        mixed, ctl = make_views(p.l, local, [("Mixed", [("L", local[0][0]), ("R", rp[0])]),
                                            ("Ctl", [("L", local[0][0])])])
        p.r.restart()
        check("rbox" not in tree_sessions(p.r), f"{label}: rbox is dormant on the remote")
        p.l.restart()
        pre_state(p, mixed, label, rp)
        t = p.client()
        ok, views = wait_resolved(p)
        check(ok and cells_of(views, mixed) == [("Local", local[0][0], None), (R, rp[0], "Dormant")],
              f"{label}: the remote cell is Dormant ({cells_of(views, mixed)})")
        run(p.r, {"ResurrectSession": {"name": "rbox"}}, t=1.0)
        check("rbox" in tree_sessions(p.r), f"{label}: the remote resurrected rbox")
        try:
            sm_open(t)
        except AssertionError as e:
            print(f"  note: {e}")
        t.send(b"\x1b", 0.5)
        woke = wait_until(lambda: (pump_all(p, 0.3),
                                   cells_of(view_list(p.l), mixed) == [("Local", local[0][0], None),
                                                                       (R, rp[0], None)])[1])
        check(woke, f"{label}: after the next remote tree the cell is live ({cells_of(view_list(p.l), mixed)})")
        no_panic(p, label)
    finally:
        p.close()


BOX_TL, BOX_TR, BOX_BL, BOX_V = "╭", "╮", "╰", "│"


def overlay_rows(t):
    """The session manager's interior rows as (text, bg), located by the
    corners around its title (copied from remote_view_cell.py)."""
    scr = t.screen
    for y, line in enumerate(t.rows_text()):
        at = line.find("Session Manager")
        if at < 0:
            continue
        left, right = line.rfind(BOX_TL, 0, at), line.find(BOX_TR, at)
        if left < 0 or right < 0:
            continue
        x0, x1 = left + 1, right
        out = []
        for yy in range(y + 1, scr.lines):
            edge = scr.buffer[yy][x0 - 1].data
            if edge == BOX_BL:
                break
            if edge != BOX_V:
                continue
            row = scr.buffer[yy]
            bgs = [row[x].bg for x in range(x0, x1)]
            out.append(("".join(row[x].data for x in range(x0, x1)).rstrip(),
                        max(set(bgs), key=bgs.count)))
        return out
    return []


def selected_row(t):
    rows = overlay_rows(t)
    if not rows:
        return None
    modal = max(set(bg for _, bg in rows), key=[bg for _, bg in rows].count)
    return next((text for text, bg in rows if bg != modal), None)


def goto(t, pred, steps=25):
    for _ in range(steps):
        row = selected_row(t)
        if row is not None and pred(row):
            return True
        t.send("j", 0.2)
    row = selected_row(t)
    return row is not None and pred(row)


def compose_over_remote_pane(t):
    """Session manager: expand `mini` down to its first pane, mark it and make a
    new View over it (the steps of remote_view_cell.py)."""
    t.prefix(b"xm", 1.0)
    t.send(b"\t", 0.3)

    def server_node(row):
        label = row.strip().lstrip("▶▼").strip()
        return not row.startswith(" ") and (label == "mini" or label.startswith("mini "))
    if not goto(t, server_node):
        return False
    for key, wait in (("l", 0.9), ("j", 0.3), ("l", 0.4), ("j", 0.3), ("l", 0.4), ("j", 0.3)):
        t.send(key, wait)
    sel = selected_row(t)
    if not (sel and sel.startswith(" " * 8)):
        t.dump("not on a pane row")
        return False
    t.send(" ", 0.4)
    t.send("v", 0.2)
    t.send("a", 0.6)
    t.send("\r", 1.5)
    return True


def pane_text(srv, pane):
    c = frame(srv)
    c.send({"SubscribePane": {"pane_id": pane, "cols": 80, "rows": 20, "size_demand": False}})
    text = ""
    for m in c.drain(1.0):
        if name_of(m) == "PaneContent":
            text = "\n".join("".join(cell["c"] for cell in row) for row in m["PaneContent"]["cells"])
    c.close()
    return text


def remote_reset():
    label = "remote_reset"
    p = Pair(label)
    try:
        old = session(p.r, "rbox")[0][0]
        old_id = None
        for m in run(p.r, "ListSessionTree", t=0.8):
            if name_of(m) == "SessionTree":
                old_id = m["SessionTree"].get("state_id")
        local = session(p.l, "main")
        t = p.client()
        check(compose_over_remote_pane(t), f"{label}: the real client composed a View over the remote pane")
        t.pump(1.0)
        views = view_list(p.l)
        made = [v for v in views or [] if any(c["conn"] == R for c in v["cells"])]
        check(len(made) == 1, f"{label}: exactly one View holds the remote cell ({views})")
        if not made:
            return
        vid = made[0]["id"]
        origin = made[0]["cells"][0].get("origin")
        check(origin is not None and origin == old_id,
              f"{label}: the client recorded the remote's state_id as the origin ({origin!r} vs {old_id!r})")
        run(p.l, {"ViewAddCells": {"id": vid, "cells": [["Local", local[0][0]]]}})
        ctl = make_views(p.l, local, [("Ctl", [("L", local[0][0])])])[0]
        t.child.terminate(force=True)
        p.tuis.remove(t)
        p.r.stop()
        shutil.rmtree(f"{p.r.rundir}/data/remux")
        p.r.start_again()
        reused = session(p.r, "fresh")[0][0]
        new_id = None
        for m in run(p.r, "ListSessionTree", t=0.8):
            if name_of(m) == "SessionTree":
                new_id = m["SessionTree"].get("state_id")
        check(reused == old and new_id not in (None, old_id),
              f"{label}: pre-state: a NEW remote pane holds the old id {old} under a new state_id ({reused}, {new_id!r})")
        p.l.restart()
        pre_state(p, vid, label, [old])
        t = p.client()
        ok, views = wait_resolved(p)
        check(ok and cells_of(views, vid) == [("Local", local[0][0], None)],
              f"{label}: the reused-id cell is dropped ({cells_of(views, vid)})")
        check(find(views, ctl) is not None, f"{label}: the control View survived")
        if enter_view(t, made[0]["name"]):
            t.send("printf 'LEAK:%s\\n' gamma\r", 1.5)
        check("LEAK:gamma" not in pane_text(p.r, reused),
              f"{label}: nothing typed into the View reached the reused pane")
        no_panic(p, label)
    finally:
        p.close()


CASES = {
    "present": present,
    "gone": gone,
    "unreachable": unreachable,
    "lazy": lazy,
    "all_gone": all_gone,
    "two_clients": two_clients,
    "remote_dormant": remote_dormant,
    "remote_reset": remote_reset,
}


def main():
    chosen = sys.argv[1:] or list(CASES)
    for name in chosen:
        print(f"--- {name}")
        CASES[name]()
    if fails:
        print(f"\n{len(fails)} FAILED")
        for f in fails:
            print(f"  {f}")
        sys.exit(1)
    print("\nALL PASS")


if __name__ == "__main__":
    main()
