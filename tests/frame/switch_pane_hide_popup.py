"""`SessionSwitchPane { hide_popup }` (protocol 29), the server half of a View's
"go to tab": two clients on one session whose tab has two panes and a visible
popup.

  control     A switches to the unfocused pane WITHOUT the field: the popup
              stays for both, and a line A types runs in the popup's shell.
  hide        A switches with `hide_popup: true`: A's and B's next frames hold
              no popup, and a line B types runs in the requested pane only.
  kept_alive  `PopupToggle` brings back the SAME shell: a variable set in it
              before the hide is still set.
  stale_pane  popup up, `hide_popup: true` for a pane not in the tab: the
              popup stays and the server logs `is not in tab`.
  mirror      B's pin, ended by the popup opening, is not revived by the hide;
              B's key reaches only the requested pane; B can arm again and then
              reaches exactly the tab's two panes, never the popup.

The cases share one rig and run in order. B never sends a message before
reading the frames a case asserts on, so every frame B holds was PUSHED, and
the panes are idle at a prompt, so no shell output can supply a frame that a
missing broadcast should have sent.

Every marker is assembled by the receiving pane's shell into
`$OUT/<$REMUX_PANE>`: the typed line holds `R:%s` and the tag apart, so the
`R:<tag>` searched for exists only where a shell ran it.

Run: python3 tests/frame/switch_pane_hide_popup.py
"""
import os
import sys
import time

from harness import Server, Client, name_of, only, PROTOCOL_VERSION  # noqa: F401
from rundirs import run_dir  # noqa: E402

RUNDIR = run_dir("rmx-sphide")
COLS, ROWS = 100, 30
OUT = f"{RUNDIR}/out"


def popup_rect(cols, rows, wpct=80, hpct=80):
    """Mirror of `popup_rect` in src/server/layout.rs, as popup_two_client.py has it."""
    aw, ah = cols, rows - 1
    w = min(max(aw * wpct // 100, 12), aw)
    h = min(max(ah * hpct // 100, 5), ah)
    return {"x": (aw - w) // 2, "y": (ah - h) // 2, "width": w, "height": h}


POPUP = popup_rect(COLS, ROWS)


class Grid:
    def __init__(self):
        self.g = []

    def apply(self, msg):
        n = name_of(msg)
        body = only(msg, n)
        if n == "FullRender":
            self.g = [[(c.get("c", " ") if isinstance(c, dict) else " ") for c in row]
                      for row in body["cells"]]
            return True
        if n == "RenderDiff":
            for ch in body["changes"]:
                y, x = ch["y"], ch["x"]
                if y < len(self.g) and x < len(self.g[y]):
                    c = ch["cell"]
                    self.g[y][x] = c.get("c", " ") if isinstance(c, dict) else " "
            return True
        return False

    def text(self):
        return "\n".join("".join(r) for r in self.g)

    def bar(self):
        return "".join(self.g[-1]) if self.g else ""

    def has_popup(self):
        r = POPUP
        try:
            return (self.g[r["y"]][r["x"]] == "╭"
                    and self.g[r["y"] + r["height"] - 1][r["x"] + r["width"] - 1] == "╯")
        except IndexError:
            return False


fails = []


def check(ok, msg):
    print(("  PASS  " if ok else "  FAIL  ") + msg)
    if not ok:
        fails.append(msg)


def feed(client, grid, t=0.8):
    frames = 0
    other = []
    for m in client.drain(t):
        if grid.apply(m):
            frames += 1
        else:
            other.append(m)
    return frames, other


def markers(tag):
    """{file name: number of `R:<tag>` lines} for every marker file."""
    out = {}
    for name in sorted(os.listdir(OUT)):
        with open(f"{OUT}/{name}") as f:
            n = sum(1 for line in f if line.strip() == f"R:{tag}")
        if n:
            out[name] = n
    return out


def mark_line(tag):
    return f"printf 'R:%s\\n' {tag} >> \"{OUT}/$REMUX_PANE\"\n".encode()


def wait_markers(tag, want_files, t=4.0):
    end = time.time() + t
    got = {}
    while time.time() < end:
        got = markers(tag)
        if len(got) >= want_files:
            time.sleep(0.4)
            return markers(tag)
        time.sleep(0.1)
    return got


def switch(client, pane_id, hide_popup=None):
    body = {"session": "main", "tab_index": 0, "pane_id": pane_id}
    if hide_popup is not None:
        body["hide_popup"] = hide_popup
    client.send({"Command": {"SessionSwitchPane": body}})


def main():
    srv = Server(RUNDIR).start()
    os.makedirs(OUT, exist_ok=True)
    ga, gb = Grid(), Grid()

    a = Client(srv.sock)
    a.hello()
    a.send({"CreateSession": {"name": "main", "folder": None}})
    a.send({"Attach": {"session_name": "main"}})
    a.send({"Resize": {"cols": COLS, "rows": ROWS}})
    time.sleep(0.4)
    a.send({"Command": "PaneSplitVertical"})
    time.sleep(0.8)
    b = Client(srv.sock)
    b.hello()
    b.send({"Resize": {"cols": COLS, "rows": ROWS}})
    b.send({"Attach": {"session_name": "main"}})
    time.sleep(0.8)
    feed(a, ga)
    feed(b, gb)

    a.send("ListSessionTree")
    tree = None
    for m in a.drain(0.8):
        if name_of(m) == "SessionTree":
            tree = m["SessionTree"]
        else:
            ga.apply(m)
    sess = [s for s in tree["unfiled"] + [s for f in tree["folders"] for s in f["sessions"]]
            if s["name"] == "main"][0]
    tab = sess["tabs"][0]
    panes = [p["id"] for p in tab["panes"]]
    check(len(panes) == 2, f"the tab has two panes: {panes}")
    left, right = panes[0], panes[1]
    # The split focused the new pane; each pane's marker file proves which
    # one a later line reached.
    for pid in panes:
        switch(a, pid)
        time.sleep(0.3)
        a.send({"Input": {"data": list(mark_line("id"))}})
        time.sleep(0.5)
    switch(a, right)
    time.sleep(0.3)
    ids = wait_markers("id", 2)
    check(sorted(ids) == sorted(f"{p}" for p in panes),
          f"each pane's shell writes to its own file: {ids}")

    print("[0] A opens the popup and sets a variable in its shell")
    b.send({"SetMirror": {"on": True, "seq": 1, "expect_tab": None}})
    _, other = feed(b, gb, 0.6)
    states = [only(m, "MirrorState") for m in other if name_of(m) == "MirrorState"]
    check({"on": True, "seq": 1} in states, f"B arms before the popup opens: {states}")

    a.send({"Command": {"PopupToggle": None}})
    time.sleep(1.0)
    feed(a, ga)
    _, other = feed(b, gb)
    states = [only(m, "MirrorState") for m in other if name_of(m) == "MirrorState"]
    check({"on": False, "seq": 1} in states, f"the popup ends B's pin: {states}")
    a.send({"Input": {"data": list(b"MARK=$(printf 'k%sv' 4242)\n")}})
    time.sleep(0.4)
    a.send({"Input": {"data": list(mark_line("pop"))}})
    pop = wait_markers("pop", 1)
    check(len(pop) == 1, f"the popup's shell has its own file: {pop}")
    popup_file = next(iter(pop), "?")
    check(popup_file not in (f"{left}", f"{right}"), "the popup is neither pane")
    feed(a, ga, 0.4)
    feed(b, gb, 0.4)

    print("[1] control: SessionSwitchPane without hide_popup")
    switch(a, left)
    fa, _ = feed(a, ga)
    feed(b, gb)
    check(fa >= 1, "A is sent a frame")
    check(ga.has_popup() and gb.has_popup(), "both grids still show the popup")
    a.send({"Input": {"data": list(mark_line("c1"))}})
    got = wait_markers("c1", 1)
    check(got == {popup_file: 1}, f"A's line ran in the popup's shell only: {got}")

    print("[2] hide: SessionSwitchPane with hide_popup for the unfocused pane")
    feed(a, ga, 0.4)
    feed(b, gb, 0.4)
    switch(a, left, True)
    fa, _ = feed(a, ga)
    fb, _ = feed(b, gb)
    check(fa >= 1 and not ga.has_popup(), f"A's next frame has no popup ({fa} frames)")
    check(fb >= 1 and not gb.has_popup(), f"B's pushed frame has no popup ({fb} frames)")
    b.send({"Input": {"data": list(mark_line("c2"))}})
    got = wait_markers("c2", 1)
    check(got == {f"{left}": 1}, f"B's line ran in the requested pane only: {got}")

    print("[3] kept alive: PopupToggle shows the same shell")
    a.send({"Command": {"PopupToggle": None}})
    time.sleep(0.8)
    feed(a, ga)
    feed(b, gb)
    check(ga.has_popup() and gb.has_popup(), "the popup is back for both")
    a.send({"Input": {"data": list(f"printf 'P<%s>\\n' \"$MARK\" > \"{RUNDIR}/mark\"\n".encode())}})
    end = time.time() + 4
    mark = ""
    while time.time() < end and not mark:
        try:
            mark = open(f"{RUNDIR}/mark").read().strip()
        except FileNotFoundError:
            time.sleep(0.1)
    check(mark == "P<k4242v>", f"the popup's shell kept its variable: {mark!r}")

    print("[4] stale pane: hide_popup for a pane not in the tab")
    feed(a, ga, 0.4)
    feed(b, gb, 0.4)
    switch(a, right + 1000, True)
    time.sleep(0.5)
    feed(a, ga)
    feed(b, gb)
    check(ga.has_popup() and gb.has_popup(), "the popup stays for both")
    check(f"pane {right + 1000} is not in tab 0 of 'main'" in srv.log(),
          "the server logs the pane is not in the tab")
    a.send({"Input": {"data": list(mark_line("c4"))}})
    got = wait_markers("c4", 1)
    check(got == {popup_file: 1}, f"input still reaches the popup: {got}")

    print("[5] mirror: the hide revives no pin; B re-arms over the tab's panes")
    feed(a, ga, 0.4)
    feed(b, gb, 0.4)
    # Its own precondition, so a failure in an earlier case cannot leave the
    # popup hidden and turn this case into a no-op.
    if not ga.has_popup():
        a.send({"Command": {"PopupToggle": None}})
        time.sleep(0.8)
        feed(a, ga)
        feed(b, gb)
    check(ga.has_popup() and gb.has_popup(), "the popup is up before the hide")
    switch(a, right, True)
    time.sleep(0.5)
    feed(a, ga)
    fb, other = feed(b, gb)
    states = [only(m, "MirrorState") for m in other if name_of(m) == "MirrorState"]
    check(states == [], f"no MirrorState pushed to B by the hide: {states}")
    check(not gb.has_popup(), "B's frame has no popup")
    check("MIRROR" not in gb.bar(), f"B's bar has no MIRROR: {gb.bar().strip()!r}")
    b.send({"Input": {"data": list(mark_line("c5"))}})
    got = wait_markers("c5", 1)
    check(got == {f"{right}": 1}, f"B's key reached the requested pane only: {got}")
    b.send({"SetMirror": {"on": True, "seq": 2, "expect_tab": None}})
    _, other = feed(b, gb)
    states = [only(m, "MirrorState") for m in other if name_of(m) == "MirrorState"]
    check({"on": True, "seq": 2} in states, f"B arms again: {states}")
    check("MIRROR 2" in gb.bar(), f"B's bar counts the tab's two panes: {gb.bar().strip()!r}")
    b.send({"Input": {"data": list(mark_line("c6"))}})
    got = wait_markers("c6", 2)
    check(got == {f"{left}": 1, f"{right}": 1},
          f"the mirrored line reached exactly the tab's panes: {got}")

    log = srv.log()
    check("panicked at" not in log, "no panic in the server log")
    a.close()
    b.close()
    srv.kill()
    print(f"\n{'FAILED: ' + str(len(fails)) if fails else 'ALL PASS'}")
    for f in fails:
        print("  - " + f)
    return 1 if fails else 0


if __name__ == "__main__":
    sys.exit(main())
