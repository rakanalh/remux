#!/usr/bin/env python3
"""Mirror mode, server half (frame harness).

`SetMirror { on: true }` pins the client to the active tab of its session.
While the pin names the active tab and that tab shows no popup, every `Input`
from the client is written to every pane of the tab, and the client's bar reads
`[MIRROR N]` instead of `[NORMAL]`.

Every pane's shell inherits `OUT` and `MIRTAG` from the server. A marker line is
typed as

    printf 'MIR:%s\\n' <word> >> "$OUT/$MIRTAG-$REMUX_PANE"

so `MIR:<word>` is assembled by the pane's own shell and never appears in the
typed text, and the file is named by the `REMUX_PANE` that `Pty::spawn`
exported. Each check is "exactly one line in every expected pane's file, and in
no other file", so a duplicate delivery or a leak fails.

Cases:

  fanout      arm on a 3-pane tab: answered `on:true` with the request's seq,
              the bar reads [MIRROR N], a marker reaches the 3 panes and neither
              pane of the second tab; the log has one `-> 3 panes of tab` line
              per mirrored message and no typed byte. After `TabNext` the pin is
              not live: the client is told `on:false` and the marker reaches the
              new tab's focused pane alone. Unarmed, the marker reaches one pane
              and the bar reads [NORMAL].
  refused     arming with no session, and with the popup visible, is answered
              `on:false` echoing the seq. A popup opened over an armed tab ends
              the pin at the next input, which goes to the popup alone.
  clear       a mirrored `^L` drops the scrollback of every receiver.
  hidden      under a fullscreen zoom and under Monocle, all 3 panes receive.
  rightclick  armed, a right press on a pane is answered with the context menu,
              as it is unarmed.
  switched    a second client switches the tab: the armed client is told
              `on:false` stamped with its last seq without sending anything, its
              bar reads [NORMAL], and its next marker reaches one pane.
  own_bar     two clients on one session, one armed: the armed one's bar reads
              [MIRROR N] and the other's [NORMAL], in both orders, so the check
              holds whichever client the shared frame is composited for.
  crossing    arm, a second client switches the tab, and the armed client sends
              a second arm without reading: it then reads an `off` stamped with
              the first seq and an `on` stamped with the second, and its marker
              reaches every pane of the NEW tab.
  scrolled    as `switched`, with the armed client's pane on the new tab
              scrolled back, so that client gets no frame: the `off` still
              arrives.
  scrolled_arm
              a client whose pane is scrolled back arms: it is sent its own
              frame, whose bar reads [MIRROR N].
  not_exit    armed, none of TabMoveBy, a tab rename, a session rename, a focus
              move, a split, a layout change or a zoom ends the pin: each is
              followed by a marker that reaches every pane, and no MirrorState.
  exits       each way out of a tab, armed on a tab of at least 2 panes where
              the trigger leaves them in place: the client is told `on:false`
              with its seq BEFORE it sends anything, and the next marker reaches
              one pane. The triggers: TabNew, TabNewInSession (the path of
              `remux new-tab`), TabClose of the pinned tab, TabGoto, a click on
              another tab's label, the last pane of the pinned tab exiting,
              another client killing the attached session (re-home),
              PaneMoveToTabTarget with the requester following, TabPrev, and
              TabMoveToSession with the requester following.
  paste       one pane with bracketed paste on and two with it off, every one
              running `cat -v` into its own file: an armed `Paste` reaches the
              ON pane inside `ESC[200~`..`ESC[201~` and each OFF pane bare, with
              the ON pane focused and again with an OFF pane focused.
  paste_unarmed
              with no pin a `Paste` reaches the input target alone, wrapped by
              that pane's own flag.
  reattach    armed, an Attach to the SAME session (a sidebar or agents jump to
              another pane of the tab) keeps the pin: no MirrorState, and the
              next marker still reaches every pane.
  rehome      on a server of its own, another client's TabMoveToSession empties
              the armed client's session and it is re-homed to the session the
              pinned tab moved to: it is told `on:false` and mirrors nothing.
  quiet_log   armed, 3 panes print for 10 s: the count of `mirror` lines in
              server.log does not change, because nothing per frame logs.

Run from the repo root:  python3 tests/frame/mirror_fanout.py [case ...]
"""
import os
import re
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from harness import Client, Server, name_of, only  # noqa: E402
from rundirs import run_dir  # noqa: E402

RUNDIR = run_dir("rmx-mirrorf")
OUT = f"{RUNDIR}/out"
COLS, ROWS = 120, 30
FAILURES = []
SEQ = [100]


def check(name, cond, detail=""):
    print(f"  {'PASS' if cond else 'FAIL'}  {name}" + ("" if cond else f"\n        {detail}"))
    if not cond:
        FAILURES.append(name)


def next_seq():
    SEQ[0] += 1
    return SEQ[0]


class Grid:
    def __init__(self):
        self.g = [[" "] * COLS for _ in range(ROWS)]

    @staticmethod
    def _ch(cell):
        return cell.get("c", " ") if isinstance(cell, dict) else " "

    def apply(self, msg):
        n = name_of(msg)
        body = only(msg, n)
        if n == "FullRender":
            for y, row in enumerate(body["cells"][:ROWS]):
                for x, cell in enumerate(row[:COLS]):
                    self.g[y][x] = self._ch(cell)
        elif n == "RenderDiff":
            for ch in body["changes"]:
                if ch["y"] < ROWS and ch["x"] < COLS:
                    self.g[ch["y"]][ch["x"]] = self._ch(ch["cell"])

    def bar(self):
        return "".join(self.g[ROWS - 1])


class Session:
    """One client attached to "main", with the frames it was sent applied."""

    def __init__(self, sock):
        self.c = Client(sock)
        self.c.hello()
        self.grid = Grid()
        self.seen = []

    def send(self, obj):
        self.c.send(obj)

    def pump(self, t=0.6):
        msgs = self.c.drain(t)
        for m in msgs:
            self.grid.apply(m)
        self.seen += msgs
        return msgs

    def take(self, name):
        """The bodies of the `name` messages seen since the last take."""
        got = [only(m, name) for m in self.seen if name_of(m) == name]
        self.seen = [m for m in self.seen if name_of(m) != name]
        return got

    def mirror_states(self):
        return [(b["on"], b["seq"]) for b in self.take("MirrorState")]

    def set_mirror(self, on):
        seq = next_seq()
        self.send({"SetMirror": {"on": on, "seq": seq}})
        self.pump(0.6)
        return seq

    def cmd(self, c, t=0.6):
        self.send({"Command": c})
        self.pump(t)

    def type(self, text, t=0.8):
        self.send({"Input": {"data": list(text.encode())}})
        self.pump(t)

    def tabs(self, session="main"):
        self.send("ListSessionTree")
        tree = None
        for m in self.pump(0.8):
            if name_of(m) == "SessionTree":
                tree = only(m, "SessionTree")
        self.take("SessionTree")
        assert tree is not None, "no SessionTree reply"
        sessions = list(tree.get("unfiled", []))
        for f in tree.get("folders", []):
            sessions += f.get("sessions", [])
        main = next(s for s in sessions if s["name"] == session)
        return [[p["id"] for p in t["panes"]] for t in main["tabs"]]

    def tab_ids(self, session="main"):
        self.send("ListSessionTree")
        tree = None
        for m in self.pump(0.8):
            if name_of(m) == "SessionTree":
                tree = only(m, "SessionTree")
        self.take("SessionTree")
        sessions = list(tree.get("unfiled", []))
        for f in tree.get("folders", []):
            sessions += f.get("sessions", [])
        main = next(x for x in sessions if x["name"] == session)
        return [t["id"] for t in main["tabs"]]

    def active_focused(self, session="main"):
        """The focused pane of `session`'s active tab, from the tree."""
        self.send("ListSessionTree")
        tree = None
        for m in self.pump(0.8):
            if name_of(m) == "SessionTree":
                tree = only(m, "SessionTree")
        self.take("SessionTree")
        sessions = list(tree.get("unfiled", []))
        for f in tree.get("folders", []):
            sessions += f.get("sessions", [])
        sess = next(x for x in sessions if x["name"] == session)
        tab = next(t for t in sess["tabs"] if t.get("is_active"))
        return next(p["id"] for p in tab["panes"] if p.get("is_focused"))

    def scrollback_lines(self, pane_id, tab_index=0):
        self.cmd({"SessionSwitchPane": {"session": "main", "tab_index": tab_index,
                                        "pane_id": pane_id}}, 0.4)
        self.take("ScrollbackInfo")
        self.send("RequestScrollbackInfo")
        self.pump(0.5)
        got = self.take("ScrollbackInfo")
        return got[-1]["total_lines"] if got else None


def marker(word):
    return f"printf 'MIR:%s\\n' {word} >> \"$OUT/$MIRTAG-$REMUX_PANE\"\n"


def receivers(word):
    """{pane_id: number of `MIR:<word>` lines} over every file in OUT."""
    out = {}
    for name in os.listdir(OUT):
        if not name.startswith("L-"):
            continue
        with open(f"{OUT}/{name}") as f:
            n = sum(1 for line in f if line.strip() == f"MIR:{word}")
        if n:
            out[int(name[2:])] = n
    return out


def expect_once(label, word, panes):
    got = receivers(word)
    want = {p: 1 for p in panes}
    check(f"{label}: MIR:{word} once in each of {sorted(panes)} and nowhere else",
          got == want, f"got {got}")


def attach(srv):
    """A second client attached to "main" at the same size."""
    b = Session(srv.sock)
    b.send({"Attach": {"session_name": "main"}})
    b.send({"Resize": {"cols": COLS, "rows": ROWS}})
    b.pump(0.8)
    return b


def attach_to(srv, session):
    b = Session(srv.sock)
    b.send({"Attach": {"session_name": session}})
    b.send({"Resize": {"cols": COLS, "rows": ROWS}})
    b.pump(0.8)
    return b


def current_session(s):
    """The session `s`'s bar names: the first word after the mode."""
    m = re.search(r"\[[A-Z]+\]\s+(\S+)", s.grid.bar())
    return m.group(1) if m else None


def frames(msgs):
    return [m for m in msgs if name_of(m) in ("FullRender", "RenderDiff", "ScrollRender")]


def setup(srv):
    s = Session(srv.sock)
    s.send({"CreateSession": {"name": "main", "folder": None}})
    s.send({"Attach": {"session_name": "main"}})
    s.send({"Resize": {"cols": COLS, "rows": ROWS}})
    s.pump(0.8)
    s.cmd("PaneSplitVertical")
    s.cmd("PaneSplitVertical")
    s.cmd("TabNew")
    s.cmd("PaneSplitVertical")
    s.cmd({"TabGoto": 0})
    time.sleep(1.0)
    s.pump(0.6)
    s.mirror_states()
    return s


def case_fanout(srv, s):
    print("fanout")
    tab0, tab1 = s.tabs()
    check("fixture: tab 0 has 3 panes, tab 1 has 2", len(tab0) == 3 and len(tab1) == 2,
          f"{tab0} {tab1}")
    log_before = srv.log().count("-> 3 panes of tab")

    seq = s.set_mirror(True)
    check("arm is answered on:true with its seq", s.mirror_states() == [(True, seq)])
    check("bar reads [MIRROR 3], counting the tab's panes", "[MIRROR 3]" in s.grid.bar(),
          repr(s.grid.bar()))
    s.type(marker("fan") + "printf 'SEC:%s\\n' hunter2pw > /dev/null\n")
    expect_once("armed", "fan", tab0)
    lines = srv.log().count("-> 3 panes of tab") - log_before
    check("one fan-out log line per mirrored message", lines == 1, f"{lines} lines")
    log = srv.log()
    check("no typed text in server.log", "hunter2pw" not in log)
    check("no typed byte list in server.log",
          ", ".join(str(b) for b in b"hunter2pw") not in log)

    s.cmd("TabNext")
    s.type(marker("moved"))
    expect_once("after TabNext", "moved", [tab1[-1]])
    check("after TabNext the client is told on:false with its last seq",
          s.mirror_states() == [(False, seq)])
    s.cmd({"TabGoto": 0})

    seq = s.set_mirror(True)
    check("re-arm is answered on:true", s.mirror_states() == [(True, seq)])
    seq = s.set_mirror(False)
    check("disarm is answered on:false with its seq", s.mirror_states() == [(False, seq)])
    s.pump(0.4)
    check("bar reads [NORMAL]", "[NORMAL]" in s.grid.bar(), repr(s.grid.bar()))
    s.type(marker("unarmed"))
    expect_once("unarmed", "unarmed", [tab0[-1]])


def case_refused(srv, s):
    print("refused")
    tab0, _ = s.tabs()
    refusals = srv.log().count("mirror refused: no session")
    lone = Session(srv.sock)
    seq = lone.set_mirror(True)
    check("no session: answered on:false with its seq", lone.mirror_states() == [(False, seq)])
    lone.c.close()
    check("the no-session refusal is logged with its reason",
          srv.log().count("mirror refused: no session") == refusals + 1)

    s.cmd({"PopupToggle": None}, 1.2)
    s.seen = []
    refusals = srv.log().count("mirror refused: popup")
    seq = s.set_mirror(True)
    check("popup visible: answered on:false with its seq", s.mirror_states() == [(False, seq)])
    check("the popup refusal is logged with its reason",
          srv.log().count("mirror refused: popup") == refusals + 1)
    # A refused arm leaves the pin as it was, so it renders nothing; the bar
    # under test is the popup toggle's own frame, read positively below so the
    # absence check cannot pass on an empty grid.
    check("popup visible: the refused arm changes nothing and sends no frame",
          not frames(s.seen), f"{len(frames(s.seen))} frame(s)")
    check("popup visible: the bar reads [NORMAL], never [MIRROR N]",
          "[NORMAL]" in s.grid.bar() and "[MIRROR" not in s.grid.bar(), repr(s.grid.bar()))
    s.cmd({"PopupToggle": None})

    seq = s.set_mirror(True)
    check("popup hidden: arm is answered on:true", s.mirror_states() == [(True, seq)])
    s.cmd({"PopupToggle": None}, 1.0)
    s.type(marker("popup"))
    got = receivers("popup")
    check("popup over an armed tab: the marker reaches one pane, not a tab pane",
          len(got) == 1 and not set(got) & set(tab0) and list(got.values()) == [1],
          f"got {got}, tab {tab0}")
    check("popup over an armed tab: told on:false with its last seq",
          s.mirror_states() == [(False, seq)])
    s.cmd({"PopupToggle": None})


def case_clear(srv, s):
    print("clear")
    tab0, _ = s.tabs()
    s.cmd({"SessionSwitchPane": {"session": "main", "tab_index": 0, "pane_id": tab0[-1]}})
    seq = s.set_mirror(True)
    check("armed", s.mirror_states() == [(True, seq)])
    s.type("seq -f 'HIST_%g' 1 200\n", 1.5)
    s.set_mirror(False)
    before = {p: s.scrollback_lines(p) for p in tab0}
    check("every pane has 200 lines of history", all(n is not None and n > 200 for n in before.values()),
          f"{before}")
    s.cmd({"SessionSwitchPane": {"session": "main", "tab_index": 0, "pane_id": tab0[-1]}})
    s.set_mirror(True)
    s.type("\x0c", 1.0)
    s.set_mirror(False)
    after = {p: s.scrollback_lines(p) for p in tab0}
    check("a mirrored ^L drops the scrollback of every receiver",
          all(n is not None and n <= ROWS for n in after.values()), f"{after}")
    s.cmd({"SessionSwitchPane": {"session": "main", "tab_index": 0, "pane_id": tab0[-1]}})
    s.mirror_states()


def case_hidden(srv, s):
    print("hidden")
    tab0, _ = s.tabs()
    seq = s.set_mirror(True)
    check("armed", s.mirror_states() == [(True, seq)])
    s.cmd("PaneToggleZoomFullscreen")
    s.type(marker("zoomed"))
    expect_once("fullscreen zoom", "zoomed", tab0)
    s.cmd("PaneToggleZoomFullscreen")
    s.cmd({"LayoutSet": "monocle"})
    s.type(marker("monocle"))
    expect_once("monocle", "monocle", tab0)
    check("neither change ended the pin", s.mirror_states() == [])
    s.cmd({"LayoutSet": "bsp"})
    s.set_mirror(False)
    s.mirror_states()


def case_rightclick(srv, s):
    print("rightclick")
    s.take("ContextMenu")
    seq = s.set_mirror(True)
    check("armed", s.mirror_states() == [(True, seq)])
    s.send({"RightClick": {"x": 10, "y": 8, "release": False}})
    s.send({"RightClick": {"x": 10, "y": 8, "release": True}})
    s.pump(0.6)
    check("armed: a right press opens the context menu", len(s.take("ContextMenu")) == 1)
    s.set_mirror(False)
    s.send({"RightClick": {"x": 10, "y": 8, "release": False}})
    s.send({"RightClick": {"x": 10, "y": 8, "release": True}})
    s.pump(0.6)
    check("unarmed: a right press opens the context menu", len(s.take("ContextMenu")) == 1)
    s.mirror_states()


def case_switched(srv, s):
    print("switched")
    _, tab1 = s.tabs()
    b = attach(srv)
    s.pump(0.4)
    seq = s.set_mirror(True)
    check("armed", s.mirror_states() == [(True, seq)])
    b.cmd("TabNext")
    s.pump(0.8)
    check("told on:false with its last seq, without sending anything",
          s.mirror_states() == [(False, seq)])
    check("bar reads [NORMAL]", "[NORMAL]" in s.grid.bar(), repr(s.grid.bar()))
    s.type(marker("switched"))
    expect_once("after the other client's TabNext", "switched", [tab1[-1]])
    b.cmd({"TabGoto": 0})
    b.c.close()
    s.pump(0.6)


def case_own_bar(srv, s):
    print("own_bar")
    b = attach(srv)
    s.pump(0.4)
    seq = b.set_mirror(True)
    s.pump(0.4)
    check("the second client is armed", b.mirror_states() == [(True, seq)])
    check("the armed client's bar reads [MIRROR N]", "[MIRROR" in b.grid.bar(), repr(b.grid.bar()))
    check("the unarmed client's bar reads [NORMAL]", "[NORMAL]" in s.grid.bar(),
          repr(s.grid.bar()))
    b.set_mirror(False)
    b.mirror_states()
    seq = s.set_mirror(True)
    b.pump(0.4)
    check("the first client is armed", s.mirror_states() == [(True, seq)])
    check("the first client, armed, reads [MIRROR N]", "[MIRROR" in s.grid.bar(),
          repr(s.grid.bar()))
    check("the second client, unarmed, reads [NORMAL]", "[NORMAL]" in b.grid.bar(),
          repr(b.grid.bar()))
    s.set_mirror(False)
    s.mirror_states()
    b.c.close()
    s.pump(0.6)


def case_crossing(srv, s):
    print("crossing")
    _, tab1 = s.tabs()
    b = attach(srv)
    s.pump(0.4)
    first = s.set_mirror(True)
    check("armed", s.mirror_states() == [(True, first)])
    b.cmd("TabNext")
    time.sleep(0.6)
    second = next_seq()
    s.send({"SetMirror": {"on": True, "seq": second}})
    s.pump(0.8)
    check("an off stamped with the first seq, then an on stamped with the second",
          s.mirror_states() == [(False, first), (True, second)])
    s.type(marker("crossed"))
    expect_once("re-armed on the new tab", "crossed", tab1)
    s.set_mirror(False)
    s.mirror_states()
    b.cmd({"TabGoto": 0})
    b.c.close()
    s.pump(0.6)


def case_scrolled(srv, s):
    print("scrolled")
    b = attach(srv)
    s.pump(0.4)
    s.cmd({"TabGoto": 1})
    s.type("seq -f 'SCR_%g' 1 200\n", 1.5)
    s.send({"ScrollDelta": {"delta": 20}})
    s.pump(0.6)
    s.cmd({"TabGoto": 0})
    seq = s.set_mirror(True)
    check("armed", s.mirror_states() == [(True, seq)])
    b.cmd("TabNext")
    msgs = s.pump(0.8)
    check("fixture: the scrolled client is sent no frame by the switch", not frames(msgs),
          f"{len(frames(msgs))} frame(s)")
    check("the scrolled client is still told on:false with its last seq",
          s.mirror_states() == [(False, seq)])
    s.send({"ScrollDelta": {"delta": -1000}})
    s.pump(0.4)
    b.cmd({"TabGoto": 0})
    b.c.close()
    s.pump(0.6)


def case_scrolled_arm(srv, s):
    print("scrolled_arm")
    s.type("seq -f 'ARM_%g' 1 200\n", 1.5)
    s.send({"ScrollDelta": {"delta": 20}})
    s.pump(0.6)
    check("fixture: scrolled back", "[NORMAL]" in s.grid.bar(), repr(s.grid.bar()))
    s.seen = []
    seq = s.set_mirror(True)
    check("armed", s.mirror_states() == [(True, seq)])
    check("a client scrolled back when it arms is sent a frame", bool(frames(s.seen)), "no frame")
    check("that frame's bar reads [MIRROR N]", "[MIRROR" in s.grid.bar(), repr(s.grid.bar()))
    s.set_mirror(False)
    s.mirror_states()
    s.send({"ScrollDelta": {"delta": -1000}})
    s.pump(0.6)


def case_not_exit(srv, s):
    print("not_exit")
    seq = s.set_mirror(True)
    check("armed", s.mirror_states() == [(True, seq)])
    steps = [
        ("TabMoveBy 1", [{"TabMoveBy": 1}], "main"),
        ("tab rename", [{"TabRename": "renamed"}], "main"),
        ("session rename", [{"SessionRename": "mainx"}], "mainx"),
        ("session rename back", [{"SessionRename": "main"}], "main"),
        ("focus move", ["PaneFocusLeft"], "main"),
        ("split", ["PaneSplitVertical"], "main"),
        ("close of a non-last pane", ["PaneClose"], "main"),
        ("layout change", ["LayoutNext"], "main"),
        ("zoom", ["PaneToggleZoomFullscreen"], "main"),
        ("unzoom", ["PaneToggleZoomFullscreen"], "main"),
        ("TabMoveBy -1", [{"TabMoveBy": -1}], "main"),
    ]
    for i, (label, cmds, session) in enumerate(steps):
        for c in cmds:
            s.cmd(c, 0.8)
        tabs = s.tabs(session)
        armed = next(t for t in tabs if len(t) >= 3)
        word = f"step{i}"
        s.type(marker(word))
        expect_once(f"after {label}", word, armed)
        check(f"after {label}: no MirrorState", s.mirror_states() == [])
    s.set_mirror(False)
    s.mirror_states()


def ended_then_one(label, s, seq, word, session="main"):
    check(f"{label}: told on:false with its seq before sending anything",
          s.mirror_states() == [(False, seq)])
    check(f"{label}: the bar reads [NORMAL]", "[NORMAL]" in s.grid.bar(), repr(s.grid.bar()))
    dest = s.active_focused(session)
    s.type(marker(word))
    got = receivers(word)
    check(f"{label}: MIR:{word} reaches exactly one pane, the destination's focused pane",
          got == {dest: 1}, f"got {got}, focused {dest}")


def arm_on_tab0(s, label):
    s.cmd({"TabGoto": 0})
    s.mirror_states()
    seq = s.set_mirror(True)
    check(f"{label}: armed", s.mirror_states() == [(True, seq)])
    return seq


def two_pane_tab(s):
    """A new tab with 2 panes, active. Returns its index."""
    s.cmd("TabNew", 0.8)
    s.cmd("PaneSplitVertical", 0.8)
    time.sleep(0.5)
    return len(s.tabs()) - 1


def case_exits(srv, s):
    print("exits")
    seq = arm_on_tab0(s, "TabNew")
    s.cmd("TabNew", 1.0)
    ended_then_one("TabNew", s, seq, "x_tabnew")
    s.cmd("TabClose", 0.8)

    seq = arm_on_tab0(s, "TabNewInSession")
    s.cmd({"TabNewInSession": {"session": "main"}}, 1.0)
    ended_then_one("TabNewInSession", s, seq, "x_newinsession")
    s.cmd("TabClose", 0.8)

    two_pane_tab(s)
    s.mirror_states()
    seq = s.set_mirror(True)
    check("TabClose: armed", s.mirror_states() == [(True, seq)])
    s.cmd("TabClose", 1.0)
    ended_then_one("TabClose of the pinned tab", s, seq, "x_tabclose")

    seq = arm_on_tab0(s, "TabGoto")
    s.cmd({"TabGoto": 1}, 1.0)
    ended_then_one("TabGoto", s, seq, "x_tabgoto")

    seq = arm_on_tab0(s, "tab click")
    bar = s.grid.bar()
    x = bar.find("Tab 2")
    check("fixture: the bar shows a `Tab 2` label", x >= 0, repr(bar))
    # The label's LAST column: the hit regions must follow the armed label's
    # real width (`[MIRROR 3]` is wider than `[NORMAL]`), so a region built
    # from the unarmed width would end two columns short of it.
    s.send({"MouseClick": {"x": x + 4, "y": ROWS - 1, "pane_id": None, "release": False}})
    s.send({"MouseClick": {"x": x + 4, "y": ROWS - 1, "pane_id": None, "release": True}})
    s.pump(1.0)
    ended_then_one("a click on Tab 2's label", s, seq, "x_tabclick")

    s.cmd({"TabGoto": 0})
    s.cmd("TabNew", 1.0)
    time.sleep(0.5)
    s.mirror_states()
    seq = s.set_mirror(True)
    check("last pane exits: armed on a 1-pane tab", s.mirror_states() == [(True, seq)])
    s.type("exit\n", 1.5)
    ended_then_one("the last pane of the pinned tab exiting", s, seq, "x_lastexit")

    s.cmd({"TabGoto": 0})
    tab0, tab1 = s.tabs()
    tab_ids = s.tab_ids()
    seq = arm_on_tab0(s, "PaneMoveToTabTarget")
    s.cmd({"PaneMoveToTabTarget": {"tab_id": tab_ids[1], "session": None}}, 1.2)
    ended_then_one("PaneMoveToTabTarget, requester following", s, seq, "x_panemove")
    s.cmd({"PaneMoveToTabTarget": {"tab_id": tab_ids[0], "session": None}}, 1.2)
    s.cmd({"TabGoto": 1})
    s.mirror_states()
    seq = s.set_mirror(True)
    check("TabPrev: armed on tab 1", s.mirror_states() == [(True, seq)])
    s.cmd("TabPrev", 1.0)
    ended_then_one("TabPrev", s, seq, "x_tabprev")
    s.cmd({"TabGoto": 0})
    check("fixture: the moved pane is back", sorted(s.tabs()[0]) == sorted(tab0),
          f"{s.tabs()[0]} vs {tab0}")
    s.send({"CreateSession": {"name": "doomed", "folder": None}})
    s.send({"Attach": {"session_name": "doomed"}})
    s.pump(0.8)
    s.cmd("PaneSplitVertical", 1.0)
    time.sleep(0.5)
    s.mirror_states()
    seq = s.set_mirror(True)
    check("kill: armed in `doomed`", s.mirror_states() == [(True, seq)])
    killer = Session(srv.sock)
    killer.send({"KillSession": {"name": "doomed"}})
    killer.pump(0.8)
    killer.c.close()
    s.pump(1.0)
    ended_then_one("another client killing the attached session", s, seq, "x_kill",
                   session=current_session(s))

    s.send({"Attach": {"session_name": "main"}})
    s.pump(0.8)
    s.mirror_states()
    w = Session(srv.sock)
    w.send({"CreateSession": {"name": "dest", "folder": None}})
    w.pump(0.8)
    w.c.close()
    idx = two_pane_tab(s)
    tab_id = s.tab_ids()[idx]
    s.mirror_states()
    seq = s.set_mirror(True)
    check("TabMoveToSession: armed", s.mirror_states() == [(True, seq)])
    s.cmd({"TabMoveToSession": {"tab_id": tab_id, "from": "main", "to": "dest"}}, 1.2)
    check("fixture: the requester followed the tab to `dest`",
          tab_id in s.tab_ids("dest"), f"{s.tab_ids('dest')}")
    ended_then_one("TabMoveToSession, requester following", s, seq, "x_tomove", session="dest")
    s.send({"Attach": {"session_name": "main"}})
    s.pump(0.8)
    s.cmd({"TabGoto": 0})
    s.mirror_states()

def focus(s, pane):
    s.cmd({"SessionSwitchPane": {"session": "main", "tab_index": 0, "pane_id": pane}}, 0.4)


def start_cats(s, prefix, on_pane, panes):
    """Park `cat -v` in every pane, writing `<prefix>L-<pane>`; bracketed paste
    on in `on_pane` alone. Typed one pane at a time, unarmed."""
    for p in panes:
        focus(s, p)
        mode = "h" if p == on_pane else "l"
        s.type(f"printf '\\033[?2004{mode}'; cat -v > \"$OUT/{prefix}$MIRTAG-$REMUX_PANE\"\n", 0.5)
    time.sleep(0.8)
    s.pump(0.4)


def cat_files(prefix):
    out = {}
    for name in os.listdir(OUT):
        if name.startswith(prefix + "L-"):
            with open(f"{OUT}/{name}") as f:
                out[int(name[len(prefix) + 2:])] = f.read()
    return out


def case_paste(srv, s):
    print("paste")
    tab0, _ = s.tabs()
    on = tab0[0]
    for label, prefix, focused in (("ON pane focused", "p1-", on), ("OFF pane focused", "p2-", tab0[1])):
        start_cats(s, prefix, on, tab0)
        focus(s, focused)
        seq = s.set_mirror(True)
        check(f"{label}: armed", s.mirror_states() == [(True, seq)])
        s.send({"Paste": {"data": list(b"PASTE:x")}})
        s.pump(0.4)
        s.type("\n\x04", 1.0)
        s.set_mirror(False)
        s.mirror_states()
        want = {p: "PASTE:x\n" for p in tab0}
        want[on] = "^[[200~PASTE:x^[[201~\n"
        got = cat_files(prefix)
        check(f"{label}: wrapped in the ON pane only, bare in the OFF panes", got == want,
              f"got {got}")
    focus(s, tab0[-1])


def case_paste_unarmed(srv, s):
    print("paste_unarmed")
    tab0, _ = s.tabs()
    on = tab0[0]
    start_cats(s, "p3-", on, tab0)
    focus(s, on)
    s.send({"Paste": {"data": list(b"PASTE:y")}})
    s.pump(0.4)
    seq = s.set_mirror(True)
    check("armed only to end the cats", s.mirror_states() == [(True, seq)])
    s.type("\n\x04", 1.0)
    s.set_mirror(False)
    s.mirror_states()
    want = {p: "\n" for p in tab0}
    want[on] = "^[[200~PASTE:y^[[201~\n"
    got = cat_files("p3-")
    check("an unarmed Paste reaches the input target alone, wrapped by its own flag",
          got == want, f"got {got}")
    focus(s, tab0[-1])


def case_reattach(srv, s):
    print("reattach")
    tab0, _ = s.tabs()
    seq = arm_on_tab0(s, "reattach")
    s.send({"Attach": {"session_name": "main"}})
    s.pump(0.8)
    check("an Attach to the same session sends no MirrorState", s.mirror_states() == [])
    s.type(marker("x_reattach"))
    expect_once("after the same-session Attach", "x_reattach", tab0)
    s.set_mirror(False)
    s.mirror_states()
    _ = seq


def case_rehome(srv, _s):
    """A and B on `solo`, whose only tab A is armed on. B moves that tab to
    `dest2` and follows it, which empties `solo`, so A is re-homed. Its own
    server, holding only those two sessions, because the server re-homes to an
    arbitrary survivor: here the only one is `dest2`, where the pinned tab is
    then the active tab, so only an explicit end on re-home stops A from
    mirroring into another session."""
    print("rehome")
    own = Server(run_dir("rmx-mirrorf2")).start()
    try:
        s = Session(own.sock)
        s.send({"CreateSession": {"name": "solo", "folder": None}})
        s.send({"Attach": {"session_name": "solo"}})
        s.send({"Resize": {"cols": COLS, "rows": ROWS}})
        s.pump(0.8)
        s.cmd("PaneSplitVertical", 1.0)
        time.sleep(0.5)
        b = attach_to(own, "solo")
        w = Session(own.sock)
        w.send({"CreateSession": {"name": "dest2", "folder": None}})
        w.pump(0.8)
        w.c.close()
        tab_id = s.tab_ids("solo")[0]
        s.mirror_states()
        seq = s.set_mirror(True)
        check("re-home: A armed on solo's only tab", s.mirror_states() == [(True, seq)])
        b.cmd({"TabMoveToSession": {"tab_id": tab_id, "from": "solo", "to": "dest2"}}, 1.2)
        s.pump(1.0)
        landed = current_session(s)
        check("fixture: A was re-homed to dest2, where the pinned tab is now active",
              landed == "dest2" and tab_id in s.tab_ids("dest2"), f"A is on {landed!r}")
        ended_then_one("re-homed by another client's TabMoveToSession", s, seq, "x_rehome",
                       session="dest2")
        b.c.close()
        s.c.close()
        check("rehome: no panic in its server.log", "panicked at" not in own.log())
    finally:
        own.kill()


def case_quiet_log(srv, s):
    print("quiet_log")
    seq = s.set_mirror(True)
    check("armed", s.mirror_states() == [(True, seq)])
    s.type("i=0; while [ $i -lt 100 ]; do date; sleep 0.1; i=$((i+1)); done\n", 0.6)
    before = srv.log().lower().count("mirror")
    time.sleep(10.5)
    s.pump(0.5)
    after = srv.log().lower().count("mirror")
    check("no mirror line is logged while the panes print", before == after,
          f"{before} -> {after}")
    s.set_mirror(False)
    s.mirror_states()


CASES = {
    "fanout": case_fanout,
    "refused": case_refused,
    "clear": case_clear,
    "hidden": case_hidden,
    "rightclick": case_rightclick,
    "switched": case_switched,
    "own_bar": case_own_bar,
    "crossing": case_crossing,
    "scrolled": case_scrolled,
    "scrolled_arm": case_scrolled_arm,
    "not_exit": case_not_exit,
    "exits": case_exits,
    "reattach": case_reattach,
    "rehome": case_rehome,
    "paste": case_paste,
    "paste_unarmed": case_paste_unarmed,
    "quiet_log": case_quiet_log,
}


def main():
    wanted = sys.argv[1:] or list(CASES)
    unknown = [w for w in wanted if w not in CASES]
    if unknown:
        raise SystemExit(f"unknown case(s): {unknown}; known: {list(CASES)}")
    os.environ["OUT"] = OUT
    os.environ["MIRTAG"] = "L"
    srv = Server(RUNDIR).start()
    os.makedirs(OUT, exist_ok=True)
    try:
        s = setup(srv)
        for name in wanted:
            CASES[name](srv, s)
        log = srv.log()
        check("no panic in server.log", "panicked at" not in log)
    finally:
        srv.kill()
    if FAILURES:
        print(f"\nFAILED: {len(FAILURES)}: {FAILURES}")
        sys.exit(1)
    print("\nall passed")


if __name__ == "__main__":
    main()
