#!/usr/bin/env python3
"""Mirror mode through the real client (PTY harness).

`Prefix m` toggles mirror mode. While it is on, the bar reads `[MIRROR N]` and
everything typed reaches every pane of the current tab.

Every pane's shell inherits `OUT` and `MIRTAG` from the server the client
spawns. A marker is typed as

    printf 'MIR:%s\\n' <word> >> "$OUT/$MIRTAG-$REMUX_PANE"

so `MIR:<word>` is assembled by each pane's own shell and is never present in
the typed text, and the file is named by the `REMUX_PANE` that `Pty::spawn`
exported. Every check is "exactly one line in each expected pane's file and in
no other file", so a duplicate delivery or a leak fails as surely as a miss.
Pane ids come from an unattached wire client's `ListSessionTree`, never from
the files under test.

The fixture is tab 1 with 3 panes and tab 2 with 2 panes, tab 1 on screen and
mirror off. Every section leaves it that way.

Sections:

  tab         `Prefix m`: the bar reads [MIRROR N]; a marker reaches the 3 panes
              of tab 1 and neither pane of tab 2
  sentence    the spec's sentence typed once to 3 `cat > file` panes gives 3
              files holding exactly that line
  toggle      `Prefix m` again: the bar reads [NORMAL] and a marker reaches the
              focused pane only
  added_pane  armed, `Prefix p v` adds a pane that receives the next marker
              (4 files); `Prefix p x` closes it and the next marker reaches 3
  hidden      armed, `Prefix z` zooms one pane; a marker still reaches all 3
  chord       armed, `Prefix p h` moves focus and a marker still reaches all 3,
              with the bar reading [MIRROR N] after the chord. The tab bar does
              not read [COMMAND] while which-key is up, armed or not, because
              no `ModeChanged` is sent for a which-key group. The root
              which-key labels a key `mirror`, and the palette lists
              `MirrorToggle`
  tab_switch  armed, `Alt-.`: the bar reads [NORMAL] before any key, and a
              marker reaches the new tab's focused pane alone; `Alt-,` back does
              not re-arm. `Prefix m` then ARMS, so the client's flag followed
              the server's end of the pin
  second_client
              a wire client attached to the same session switches the tab: the
              PTY client's bar leaves [MIRROR N] with no key from it, and
              `Prefix m` then ARMS on the new tab. Repeated with the PTY
              client's pane on the destination tab scrolled back, so it gets no
              frame: its log shows it adopted the end before any key, and once
              it scrolls back down the bar reads [NORMAL] and `Prefix m` arms
  session_switch
              armed, `Alt-s` to a second session: the bar reads [NORMAL] and a
              marker reaches one pane there; `Alt-o` back does not re-arm
  popup       armed, `Alt-p`: the bar reads [NORMAL] and a marker reaches the
              popup alone; `Prefix m` with the popup up never shows [MIRROR N];
              with the popup closed `Prefix m` arms
  esc         every pane runs `cat -v`; armed, `A` Enter, `Esc`, `B` Enter: the
              bar reads [NORMAL], the focused file holds A and B, the others A
              alone, and no file holds `^[`. Unarmed, the next `Esc` reaches
              the focused pane as `^[`
  bindings    every pane runs `cat -v`; armed, `Alt-h` and `Prefix p l` move
              focus and put no `^[h`, `^[l` or `^A` in any file, the bar reads
              [MIRROR N] after the chord, the unbound `Alt-x` reaches all three as
              `^[x`, and an `Esc` after the chord leaves mirror and reaches none
  paste       one pane with bracketed paste on and two with it off, each on
              `cat -v`, an OFF pane focused: an armed paste reaches the ON pane
              inside `ESC[200~`..`ESC[201~` and each OFF pane bare. Unarmed, a
              paste goes out as `Input`, never as `Paste`
  sendkey     every pane runs `cat -v`; armed, the default send-prefix chord
              (`Prefix a`, a `SendKey` inside a chain) puts `^A` in all three
              files; unarmed, in the focused pane's alone
  paneclear   armed, `PaneClear` (`Super-l`) clears the focused pane only: its
              shell redraws, and the marker each other pane printed stays
  mouse       every pane tracks the mouse under `cat -v`; armed, a click on one
              pane reaches that pane alone
  view        a View of a tab-1 cell, a tab-2 cell, a fake-remote cell and the
              tab-1 pane again; armed in the View the client-drawn bar reads
              [MIRROR N] and a marker reaches each distinct pane once, the remote
              one included, and no other pane; `Esc` leaves mirror
  view_exit   `Prefix w q`, a session jump, entering another View and the View
              being deleted by another client each end mirror; re-entering the
              View does not re-arm
  view_session_visible
              a cell whose pane another client shows in its session: unarmed,
              focused input to it is suppressed; armed, it receives
  view_zoom   a fullscreen and a float View zoom keep every cell receiving
  view_paste  one 2004-ON cell and two OFF cells (one remote), each on `cat -v`:
              an armed paste is wrapped in the ON pane and bare in the OFF ones,
              with the ON cell focused and again with the remote OFF cell
  alt_i       every pane runs `cat -v`; the default `Alt-i` arms (the next line
              reaches all three) and disarms (the next reaches the focused pane
              alone), and no file holds `^[i`; `Alt-I` is not the toggle and
              reaches the focused pane as `^[I`. In a View `Alt-i` arms and
              disarms too
  colour      the [MIRROR N] chip carries the default red background on a tab
              (server-drawn) and in a View (client-drawn); a client and server
              whose config sets `mode_mirror_bg` draw that colour in both
  paste_modes armed on a tab with `cat -v` in every pane, a paste in Visual mode
              and one into a rename prompt reach the focused pane alone; armed
              in a View, a paste into the View-rename prompt reaches the
              focused cell's pane alone
  paste_inject
              unarmed, a paste carrying a C1 end marker (U+009B `201~`) reaches
              a 2004 pane wrapped, with the marker stripped
  tab_to_view armed on a tab, entering a View ends mirror: the View bar reads
              [NORMAL], an `Esc` reaches the focused cell as `^[`, and a marker
              reaches one pane
  remote_tab  on the fake remote's session: armed, the bar reads [MIRROR N] and a
              marker and a paste reach both remote panes; switching back to the
              local session reads [NORMAL]; killing the relay while armed on
              the remote reads [NORMAL] with no panic
  palette     armed, opening the palette, typing and closing it keeps mirror,
              and nothing typed into the palette reaches a pane
  view_sendkey
              armed in a View, `Prefix a` puts `^A` in every cell's pane
  view_cells  armed in a View, a cell added and a cell removed by another
              client: the next marker follows the new set of cells
  alive       the client is alive and neither log holds a panic

Run from the repo root:  python3 tests/pty/mirror_mode.py [section ...] [-v]
"""
import os
import re
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))),
                                "frame"))
from pty_harness import BIN, Tui  # noqa: E402
from rundirs import kill_relays, relay_pids, run_dir  # noqa: E402
from harness import Client, Server, name_of, only  # noqa: E402

RUNDIR = run_dir("rmx-mirror")
OUT = f"{RUNDIR}/out"
# The fake remote: a second isolated server, reached by an `ssh` shim that
# execs the real relay against it. Its panes are tagged `R`.
REMOTE_DIR = run_dir("rmx-mirror-r")
SHIM_DIR = f"{REMOTE_DIR}-bin"
CONFIG = '[remotes.mini]\nssh = "whatever"\nremux_path = "remux"\n'
COLS, ROWS = 140, 40
ESC = b"\x1b"
SENTENCE = "I am going to sleep, continue without me"
VERBOSE = "-v" in sys.argv
FAILS = []


def check(cond, msg, detail=""):
    print(("  PASS  " if cond else "  FAIL  ") + msg + ("" if cond else f"\n        {detail}"))
    if not cond:
        FAILS.append(msg)


def wire(sock=None):
    c = Client(sock or f"{RUNDIR}/run/remux.sock")
    c.hello()
    return c


def tabs(t, session="main"):
    """[[(pane_id, is_focused)]] for each tab of `session`, from the server."""
    c = Client(f"{RUNDIR}/run/remux.sock")
    try:
        c.hello()
        c.send("ListSessionTree")
        for m in c.drain(1.0):
            if name_of(m) != "SessionTree":
                continue
            tree = only(m, "SessionTree")
            sessions = list(tree["unfiled"])
            for f in tree["folders"]:
                sessions += f["sessions"]
            main = next(s for s in sessions if s["name"] == session)
            return [[(p["id"], p["is_focused"]) for p in tab["panes"]] for tab in main["tabs"]]
    finally:
        c.close()
    raise AssertionError("no SessionTree reply")


def ids(tab):
    return [p for p, _ in tab]


def focused(tab):
    return [p for p, f in tab if f]


def bar(t):
    return t.rows_text()[-1]


def marker(t, word, settle=1.0):
    t.send(f"printf 'MIR:%s\\n' {word} >> \"$OUT/$MIRTAG-$REMUX_PANE\"\r", settle)


def receivers(word):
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
    check(got == want, f"{label}: MIR:{word} once in each of {sorted(panes)} and nowhere else",
          f"got {got}")


def arm(t, label):
    t.prefix(b"m", 0.8)
    if VERBOSE:
        t.dump(label)
    check("[MIRROR" in bar(t), f"{label}: the bar reads [MIRROR N]", repr(bar(t)))


def disarm(t, label):
    t.prefix(b"m", 0.8)
    check("[NORMAL]" in bar(t), f"{label}: the bar reads [NORMAL]", repr(bar(t)))


def setup(t):
    t.pump(1.5)
    t.prefix(b"pv", 0.8)
    t.prefix(b"pv", 0.8)
    t.prefix(b"tn", 1.0)
    t.prefix(b"pv", 0.8)
    t.prefix(b"t1", 1.0)
    t.pump(1.0)
    layout = tabs(t)
    check(len(layout) == 2 and len(layout[0]) == 3 and len(layout[1]) == 2,
          "fixture: tab 1 has 3 panes, tab 2 has 2", f"{layout}")
    check("[NORMAL]" in bar(t), "fixture: the bar reads [NORMAL]", repr(bar(t)))


def section_tab(t):
    print("tab")
    tab1, tab2 = tabs(t)
    arm(t, "tab")
    check("[MIRROR 3]" in bar(t), "the label counts the 3 panes of the tab", repr(bar(t)))
    marker(t, "tab")
    expect_once("armed", "tab", ids(tab1))
    check(not set(receivers("tab")) & set(ids(tab2)), "no pane of tab 2 received it")
    disarm(t, "tab")


def section_sentence(t):
    print("sentence")
    tab1, _ = tabs(t)
    arm(t, "sentence")
    t.send("cat > \"$OUT/S-$MIRTAG-$REMUX_PANE\"\r", 0.8)
    t.send(SENTENCE + "\r", 0.8)
    t.send(b"\x04", 1.0)
    got = {}
    for name in os.listdir(OUT):
        if name.startswith("S-L-"):
            with open(f"{OUT}/{name}") as f:
                got[int(name[4:])] = f.read()
    want = {p: SENTENCE + "\n" for p in ids(tab1)}
    check(got == want, "each of the 3 panes holds exactly the sentence", f"got {got}")
    disarm(t, "sentence")


def section_toggle(t):
    print("toggle")
    tab1, _ = tabs(t)
    arm(t, "toggle")
    disarm(t, "toggle")
    marker(t, "toggled")
    expect_once("after the second Prefix m", "toggled", focused(tab1))


def section_added_pane(t):
    print("added_pane")
    arm(t, "added_pane")
    t.prefix(b"pv", 1.5)
    tab1, _ = tabs(t)
    check(len(tab1) == 4, "Prefix p v added a fourth pane", f"{tab1}")
    check("[MIRROR 4]" in bar(t), "added_pane: the label counts the added pane", repr(bar(t)))
    marker(t, "four")
    expect_once("with the added pane", "four", ids(tab1))
    t.prefix(b"px", 1.2)
    tab1, _ = tabs(t)
    check(len(tab1) == 3, "Prefix p x closed it", f"{tab1}")
    check("[MIRROR 3]" in bar(t), "added_pane: the label drops the closed pane", repr(bar(t)))
    marker(t, "three")
    expect_once("after the close", "three", ids(tab1))
    disarm(t, "added_pane")


def section_hidden(t):
    print("hidden")
    tab1, _ = tabs(t)
    arm(t, "hidden")
    t.prefix(b"z", 1.0)
    if VERBOSE:
        t.dump("zoomed")
    marker(t, "zoomed")
    expect_once("zoomed", "zoomed", ids(tab1))
    t.prefix(b"z", 1.0)
    disarm(t, "hidden")


def section_chord(t):
    print("chord")
    tab1, _ = tabs(t)
    before = focused(tab1)
    arm(t, "chord")
    t.prefix(b"p", 0.6)
    check(t.has("focus left"), "Prefix p: the Pane which-key is up")
    t.send(b"h", 0.8)
    if VERBOSE:
        t.dump("after Prefix p h")
    check("[MIRROR" in bar(t), "after Prefix p h: the bar reads [MIRROR N]", repr(bar(t)))
    tab1, _ = tabs(t)
    check(focused(tab1) != before, "Prefix p h moved focus", f"{before} -> {focused(tab1)}")
    marker(t, "chord")
    expect_once("after the chord", "chord", ids(tab1))
    disarm(t, "chord")
    t.prefix(b"p", 0.4)
    t.send(b"l", 0.8)

    t.child.send(b"\x01")
    t.pump(0.8)
    rows = t.rows_text()
    check(any(re.search(r"(?<![\w/-])m mirror(?![\w-])", r) for r in rows),
          "the root which-key lists `m mirror`")
    t.send(ESC, 0.6)
    t.prefix(b":", 0.8)
    t.send("mirror", 0.8)
    if VERBOSE:
        t.dump("palette")
    check(any("MirrorToggle" in r for r in t.rows_text()), "the palette lists `MirrorToggle`")
    t.send(ESC, 0.8)
    check("[NORMAL]" in bar(t), "chord: back to [NORMAL]", repr(bar(t)))


def all_panes():
    return {p for session in ("main", "other") for tab in tabs(None, session) for p in ids(tab)}


def section_tab_switch(t):
    print("tab_switch")
    tab1, tab2 = tabs(t)
    arm(t, "tab_switch")
    t.send(b"\x1b.", 1.0)
    check("[NORMAL]" in bar(t), "after Alt-. the bar reads [NORMAL] before any key", repr(bar(t)))
    marker(t, "nexttab")
    expect_once("after Alt-.", "nexttab", focused(tab2))
    t.send(b"\x1b,", 1.0)
    check("[NORMAL]" in bar(t), "after Alt-, back the bar still reads [NORMAL]", repr(bar(t)))
    marker(t, "backtab")
    expect_once("after Alt-, back", "backtab", focused(tab1))
    arm(t, "tab_switch: Prefix m after the server ended the pin")
    disarm(t, "tab_switch")


def wheel(t, up, n, col=COLS - 20, row=10):
    code = 64 if up else 65
    for _ in range(n):
        t.child.send(f"\x1b[<{code};{col};{row}M".encode())
        time.sleep(0.03)
    t.pump(0.6)


def section_second_client(t):
    print("second_client")
    b = wire()
    b.send({"Attach": {"session_name": "main"}})
    b.send({"Resize": {"cols": COLS, "rows": ROWS}})
    b.drain(0.8)
    try:
        _, tab2 = tabs(t)
        arm(t, "second_client")
        b.send({"Command": "TabNext"})
        b.drain(1.0)
        t.pump(0.5)
        check("[MIRROR" not in bar(t), "the other client's switch takes [MIRROR N] off the bar",
              repr(bar(t)))
        t.send("cat -v >> \"$OUT/esc2-$MIRTAG-$REMUX_PANE\"\r", 0.8)
        t.send(b"\x1b", 0.3)
        t.send(b"\r", 0.6)
        t.send(b"\x04", 0.8)
        got = files("esc2-")
        check(got == {p: "^[\n" for p in focused(tab2)},
              "after the other client's switch the next Esc reaches the focused pane as ^[",
              f"got {got}")
        arm(t, "second_client: Prefix m after the other client's switch")
        marker(t, "other")
        expect_once("re-armed on the new tab", "other", ids(tab2))
        disarm(t, "second_client")
        b.send({"Command": {"TabGoto": 0}})
        b.drain(1.0)
        t.pump(0.5)

        print("second_client (scrolled)")
        t.send(b"\x1b.", 1.0)
        t.send("seq -f 'SCR_%g' 1 300\r", 1.5)
        wheel(t, True, 10)
        check(not any("SCR_300" in r for r in t.rows_text()),
              "fixture: the pane on tab 2 is scrolled back")
        t.send(b"\x1b,", 1.0)
        arm(t, "second_client scrolled")
        ended = t.log("client").count("(server)")
        b.send({"Command": "TabNext"})
        b.drain(1.0)
        t.pump(0.8)
        check(t.log("client").count("(server)") == ended + 1,
              "scrolled: the client adopted the server's end before any key",
              t.log("client")[-600:])
        wheel(t, False, 40)
        check("[NORMAL]" in bar(t), "scrolled: back at the tail the bar reads [NORMAL]",
              repr(bar(t)))
        arm(t, "second_client scrolled: Prefix m")
        disarm(t, "second_client scrolled")
        b.send({"Command": {"TabGoto": 0}})
        b.drain(1.0)
        t.pump(0.5)
    finally:
        b.close()


def section_session_switch(t):
    print("session_switch")
    w = wire()
    w.send({"CreateSession": {"name": "other", "folder": None}})
    w.send({"Attach": {"session_name": "other"}})
    w.send({"Resize": {"cols": COLS, "rows": ROWS}})
    w.drain(0.6)
    w.send({"Command": "PaneSplitVertical"})
    w.drain(1.0)
    w.close()
    t.pump(0.8)
    other = tabs(t, "other")[0]
    check(len(other) == 2, "fixture: the second session has 2 panes", f"{other}")
    tab1, _ = tabs(t)
    arm(t, "session_switch")
    t.send(b"\x1bs", 1.0)
    t.send(b"j", 0.4)
    t.send(b"\r", 1.2)
    check("other" in bar(t), "fixture: Alt-s reached the second session", repr(bar(t)))
    check("[NORMAL]" in bar(t), "after the session switch the bar reads [NORMAL]", repr(bar(t)))
    marker(t, "session")
    expect_once("after the session switch", "session", focused(tabs(t, "other")[0]))
    t.send(b"\x1bo", 1.2)
    check("main" in bar(t) and "[NORMAL]" in bar(t),
          "Alt-o back to main does not re-arm", repr(bar(t)))
    marker(t, "sessionback")
    expect_once("back in main", "sessionback", focused(tab1))


def section_popup(t):
    print("popup")
    tab1, tab2 = tabs(t)
    arm(t, "popup")
    t.send(b"\x1bp", 1.5)
    check("[NORMAL]" in bar(t), "the popup takes [MIRROR N] off the bar", repr(bar(t)))
    marker(t, "popup", 1.5)
    got = receivers("popup")
    check(len(got) == 1 and list(got.values()) == [1] and not set(got) & set(ids(tab1) + ids(tab2)),
          "with the popup up a marker reaches the popup alone", f"got {got}")
    t.prefix(b"m", 1.0)
    check("[MIRROR" not in bar(t), "Prefix m with the popup up never shows [MIRROR N]",
          repr(bar(t)))
    marker(t, "popup2", 1.5)
    got2 = receivers("popup2")
    check(set(got2) == set(got), "after the refused arm the marker still reaches the popup alone",
          f"got {got2}")
    t.send(b"\x1bp", 1.2)
    arm(t, "popup closed: Prefix m")
    disarm(t, "popup")


def files(prefix):
    """{pane_id: content} of every `<prefix>L-<pane>` file in OUT."""
    out = {}
    for name in os.listdir(OUT):
        if name.startswith(prefix + "L-"):
            with open(f"{OUT}/{name}") as f:
                out[int(name[len(prefix) + 2:])] = f.read()
    return out


def section_esc(t):
    print("esc")
    tab1, _ = tabs(t)
    arm(t, "esc")
    t.send("cat -v >> \"$OUT/esc-$MIRTAG-$REMUX_PANE\"\r", 0.8)
    t.send("A\r", 0.6)
    t.send(b"\x1b", 0.8)
    check("[NORMAL]" in bar(t), "Esc leaves mirror: the bar reads [NORMAL]", repr(bar(t)))
    t.send("B\r", 0.6)
    t.send(b"\x1b", 0.3)
    t.send("C\r", 0.6)
    arm(t, "esc: re-arm to end the cats")
    t.send(b"\x04", 0.8)
    disarm(t, "esc")
    got = files("esc-")
    want = {p: "A\n" for p in ids(tab1)}
    for p in focused(tab1):
        want[p] = "A\nB\n^[C\n"
    check(got == want, "the focused file holds A, B and the unarmed ^[C; the others A alone",
          f"got {got}")


def section_bindings(t):
    print("bindings")
    tab1, _ = tabs(t)
    start = focused(tab1)
    arm(t, "bindings")
    t.send("cat -v >> \"$OUT/bind-$MIRTAG-$REMUX_PANE\"\r", 0.8)
    t.send(b"\x1bh", 0.8)
    moved = focused(tabs(t)[0])
    check(moved != start, "Alt-h moved focus", f"{start} -> {moved}")
    t.prefix(b"pl", 0.8)
    check(focused(tabs(t)[0]) == start, "Prefix p l moved it back", f"{focused(tabs(t)[0])}")
    check("[MIRROR" in bar(t), "after the chord the bar reads [MIRROR N]", repr(bar(t)))
    t.send(b"\x1bx", 0.4)
    t.send("Z\r", 0.8)
    t.send(b"\x1b", 0.8)
    check("[NORMAL]" in bar(t), "Esc after the chord leaves mirror: the bar reads [NORMAL]",
          repr(bar(t)))
    arm(t, "bindings: re-arm to end the cats")
    t.send(b"\x04", 0.8)
    disarm(t, "bindings")
    got = files("bind-")
    want = {p: "^[xZ\n" for p in ids(tab1)}
    check(got == want, "only the unbound Alt-x and the text reach the panes, in all three; "
          "the Esc after the chord reaches none", f"got {got}")


def section_paste(t):
    print("paste")
    tab1, _ = tabs(t)
    order = ids(tab1)
    t.send(b"\x1bh", 0.5)
    t.send(b"\x1bh", 0.5)
    for i, pane in enumerate(order):
        mode = "h" if i == 0 else "l"
        t.send(f"printf '\\033[?2004{mode}'; cat -v > \"$OUT/paste-$MIRTAG-$REMUX_PANE\"\r", 0.6)
        if i + 1 < len(order):
            t.send(b"\x1bl", 0.5)
    t.pump(0.6)
    check(focused(tabs(t)[0]) == [order[-1]], "fixture: an OFF pane is focused",
          f"{focused(tabs(t)[0])}")
    arm(t, "paste")
    t.send(b"\x1b[200~PASTE:x\x1b[201~", 0.8)
    t.send(b"\r", 0.5)
    t.send(b"\x04", 0.8)
    disarm(t, "paste")
    want = {p: "PASTE:x\n" for p in order}
    want[order[0]] = "^[[200~PASTE:x^[[201~\n"
    got = files("paste-")
    check(got == want, "wrapped in the ON pane only, bare in the OFF panes", f"got {got}")

    armed_pastes = t.log("server").count("msg=Paste(7 bytes)")
    check(armed_pastes == 1, "the armed paste reached the server as one Paste",
          f"{armed_pastes} Paste(7 bytes) lines")
    def unarmed_forms(log):
        return log.count("msg=Input(4 bytes)") + log.count("msg=Input(16 bytes)")

    pastes = t.log("server").count("msg=Paste(")
    inputs = unarmed_forms(t.log("server"))
    t.send(b"\x1b[200~NOPE\x1b[201~", 0.8)
    t.send(b"\x15", 0.4)
    log = t.log("server")
    check(log.count("msg=Paste(") == pastes, "unarmed, a paste is never sent as Paste")
    check("PASTE:x" not in t.log("client") and "PASTE:x" not in log,
          "the pasted text is in neither log")
    check(unarmed_forms(log) == inputs + 1,
          "unarmed, a paste goes out as one Input (4 bytes bare or 16 wrapped)")


def section_sendkey(t):
    print("sendkey")
    tab1, _ = tabs(t)
    arm(t, "sendkey")
    t.send("cat -v >> \"$OUT/sk-$MIRTAG-$REMUX_PANE\"\r", 0.8)
    t.prefix(b"a", 0.6)
    t.send(b"\r", 0.5)
    disarm(t, "sendkey")
    t.prefix(b"a", 0.6)
    t.send(b"\r", 0.5)
    arm(t, "sendkey: re-arm to end the cats")
    t.send(b"\x04", 0.8)
    disarm(t, "sendkey")
    want = {p: "^A\n" for p in ids(tab1)}
    for p in focused(tab1):
        want[p] = "^A\n^A\n"
    got = files("sk-")
    check(got == want, "armed, ^A in every pane; unarmed, in the focused pane alone",
          f"got {got}")


def clr_markers(t):
    return {int(m.group(1)) for r in t.rows_text() for m in re.finditer(r"CLR:(\d+)", r)}


def section_paneclear(t):
    print("paneclear")
    tab1, _ = tabs(t)
    arm(t, "paneclear")
    t.send("printf 'CLR:%s\\n' \"$REMUX_PANE\"\r", 1.0)
    before = clr_markers(t)
    check(before == set(ids(tab1)), "fixture: every pane printed its marker", f"{before}")
    t.send(b"\x1b[108;9u", 1.2)
    after = clr_markers(t)
    want = set(ids(tab1)) - set(focused(tab1))
    check(after == want, "armed, PaneClear cleared the focused pane alone", f"{before} -> {after}")
    disarm(t, "paneclear")


def section_mouse(t):
    print("mouse")
    tab1, _ = tabs(t)
    arm(t, "mouse")
    t.send("printf '\\033[?1000h'; cat -v > \"$OUT/ms-$MIRTAG-$REMUX_PANE\"\r", 1.0)
    first = ids(tab1)[0]
    t.child.send(b"\x1b[<0;10;10M")
    time.sleep(0.05)
    t.child.send(b"\x1b[<0;10;10m")
    t.pump(0.8)
    t.send(b"\r", 0.5)
    t.send(b"\x04", 0.8)
    t.send("printf '\\033[?1000l'\r", 0.6)
    disarm(t, "mouse")
    got = files("ms-")
    clicked = {p for p, c in got.items() if c.strip()}
    check(clicked == {first}, "armed, the click reached the clicked pane alone",
          f"got {got}")
    t.prefix(b"pl", 0.4)
    t.prefix(b"pl", 0.4)


def marks(word):
    """{(tag, pane_id): number of `MIR:<word>` lines} over every marker file."""
    out = {}
    for name in os.listdir(OUT):
        m = re.fullmatch(r"([LR])-(\d+)", name)
        if not m:
            continue
        with open(f"{OUT}/{name}") as f:
            n = sum(1 for line in f if line.strip() == f"MIR:{word}")
        if n:
            out[(m.group(1), int(m.group(2)))] = n
    return out


class Fixture:
    """The fake remote and the shared View `mv`, built on first use."""

    def __init__(self):
        self.remote = None
        self.view_id = None
        self.cells = {}

    def start_remote(self):
        os.makedirs(SHIM_DIR, exist_ok=True)
        saved = {k: os.environ.get(k) for k in ("OUT", "MIRTAG")}
        os.environ.update(OUT=OUT, MIRTAG="R")
        try:
            self.remote = Server(REMOTE_DIR).start()
        finally:
            for k, v in saved.items():
                if v is None:
                    os.environ.pop(k, None)
                else:
                    os.environ[k] = v
        shim = f"{SHIM_DIR}/ssh"
        with open(shim, "w") as f:
            f.write("#!/bin/sh\n"
                    f"export XDG_RUNTIME_DIR={REMOTE_DIR}/run\n"
                    f"export XDG_STATE_HOME={REMOTE_DIR}/state\n"
                    f"export XDG_DATA_HOME={REMOTE_DIR}/data\n"
                    f"echo $$ >> {relay_pids()}\n"
                    f"exec {BIN} relay\n")
        os.chmod(shim, 0o755)
        w = Client(self.remote.sock)
        w.hello()
        w.send({"CreateSession": {"name": "rbox", "folder": None}})
        w.send({"Attach": {"session_name": "rbox"}})
        w.send({"Resize": {"cols": 100, "rows": 30}})
        w.drain(1.0)
        w.send({"Command": "PaneSplitVertical"})
        w.drain(1.0)
        w.send("ListSessionTree")
        for m in w.drain(0.8):
            if name_of(m) == "SessionTree":
                tree = only(m, "SessionTree")
                panes = tree["unfiled"][0]["tabs"][0]["panes"]
                self.remote_panes = [p["id"] for p in panes]
                self.remote_pane = self.remote_panes[0]
        w.send("Detach")
        w.drain(0.3)
        w.close()

    def view_list(self, c):
        for m in reversed(c.drain(0.8)):
            if name_of(m) == "ViewList":
                return only(m, "ViewList")["views"]
        return []

    def make_view(self, t, name="mv"):
        """Create `name` on the local server: cells a (tab 1), b (tab 2), c (the
        remote), and a again. Returns its id."""
        tab1, tab2 = tabs(t)
        self.a, self.b = ids(tab1)[0], ids(tab2)[0]
        c = wire()
        try:
            c.send({"ViewCreate": {"name": name}})
            vid = None
            for m in c.drain(0.8):
                if name_of(m) == "ViewCreated":
                    vid = only(m, "ViewCreated")["id"]
            assert vid is not None, "no ViewCreated"
            c.send({"ViewAddCells": {"id": vid, "cells": [
                ["Local", self.a], ["Local", self.b],
                [{"Remote": "mini"}, self.remote_pane], ["Local", self.a]]}})
            views = self.view_list(c)
        finally:
            c.close()
        view = next(v for v in views if v["id"] == vid)
        self.view_id = vid
        self.cells = {(cell["conn"] if isinstance(cell["conn"], str) else "R", cell["pane_id"]): cell["id"]
                      for cell in view["cells"]}
        self.cell_count = len(view["cells"])
        return vid

    def expected(self):
        return {("L", self.a): 1, ("L", self.b): 1, ("R", self.remote_pane): 1}


FIX = Fixture()

SWITCHER_TITLE = "Switch Session"


def switcher_rows(t):
    """(text, bg) of each interior row of the open switcher."""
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


def switch_to(t, pred, label):
    """Alt-s, move the highlight to the first row `pred` accepts, Enter."""
    t.send(b"\x1bs", 1.0)
    for _ in range(20):
        row = switcher_selected(t)
        if row is not None and pred(row):
            t.send(b"\r", 1.5)
            return True
        t.send(b"j", 0.2)
    t.dump(f"switcher: no row for {label}")
    t.send(b"\x1b", 0.4)
    return False


def enter_view(t, name="mv"):
    ok = switch_to(t, lambda r: r.split()[-1:] == [name] or r.endswith(" " + name) or r == name,
                   f"view {name}")
    t.pump(2.0)
    return ok


def view_ready(t, timeout=10.0):
    """Wait until no cell says it is waiting or connecting."""
    end = time.time() + timeout
    while time.time() < end:
        text = "\n".join(t.rows_text())
        if "waiting for" not in text and "connecting to" not in text:
            return True
        t.pump(0.3)
    return False


def ensure_view(t):
    if FIX.remote is None:
        FIX.start_remote()
    if FIX.view_id is None:
        FIX.make_view(t)


def section_view(t):
    print("view")
    ensure_view(t)
    check(FIX.cell_count == 4, "fixture: the View holds 4 cells, one pane twice",
          f"{FIX.cell_count} cells")
    check(enter_view(t), "fixture: the switcher entered the View")
    check(view_ready(t), "fixture: every cell streams, the remote one included")
    check("[NORMAL]" in bar(t), "in the View the bar reads [NORMAL]", repr(bar(t)))
    t.prefix(b"m", 0.8)
    check("[MIRROR 3]" in bar(t), "Prefix m in the View: the client-drawn bar counts the 3 "
          "distinct panes of its 4 cells", repr(bar(t)))
    marker(t, "view", 1.5)
    got = marks("view")
    check(got == FIX.expected(), "a marker reaches each distinct pane once, the remote's "
          "included, and no other pane", f"got {got}, want {FIX.expected()}")
    t.send(b"\x1b", 0.8)
    check("[NORMAL]" in bar(t), "Esc in the View leaves mirror: the bar reads [NORMAL]",
          repr(bar(t)))
    marker(t, "viewesc", 1.5)
    got = marks("viewesc")
    check(len(got) == 1 and list(got.values()) == [1],
          "after Esc a marker reaches the focused cell's pane alone", f"got {got}")
    t.prefix(b"wq", 1.5)
    check("[MIRROR" not in bar(t) and "main" in bar(t), "Prefix w q is back on the session",
          repr(bar(t)))


def rearms(t, label):
    """`Prefix m` arms again, proving the client's own flag was cleared by the
    exit; then disarm."""
    t.prefix(b"m", 0.8)
    check("[MIRROR" in bar(t), f"{label}: Prefix m arms again", repr(bar(t)))
    t.prefix(b"m", 0.8)


def one_receiver(label, word):
    got = marks(word)
    check(len(got) == 1 and list(got.values()) == [1], f"{label}: a marker reaches one pane",
          f"got {got}")


def section_view_exit(t):
    print("view_exit")
    ensure_view(t)
    enter_view(t)
    view_ready(t)
    t.prefix(b"m", 0.8)
    check("[MIRROR" in bar(t), "armed in the View", repr(bar(t)))
    t.prefix(b"wq", 1.5)
    # Not [NORMAL]: leaving a View with `Prefix w q` leaves the server's bar
    # reading [COMMAND], armed or not, which is master behaviour.
    check("[MIRROR" not in bar(t) and "main" in bar(t),
          "Prefix w q: back on the session, the bar no longer reads [MIRROR N]", repr(bar(t)))
    marker(t, "vx_close", 1.2)
    one_receiver("after Prefix w q", "vx_close")
    rearms(t, "after Prefix w q")
    enter_view(t)
    view_ready(t)
    check("[NORMAL]" in bar(t), "re-entering the View does not re-arm", repr(bar(t)))
    marker(t, "vx_reenter", 1.2)
    one_receiver("after re-entering", "vx_reenter")

    t.prefix(b"m", 0.8)
    check("[MIRROR" in bar(t), "armed again in the View", repr(bar(t)))
    check(switch_to(t, lambda r: r.split()[:1] == ["main"] or r.startswith("main"), "session main"),
          "fixture: the switcher jumped to session main")
    check("[NORMAL]" in bar(t) and "main" in bar(t), "a session jump: the bar reads [NORMAL]",
          repr(bar(t)))
    marker(t, "vx_jump", 1.2)
    one_receiver("after the session jump", "vx_jump")
    rearms(t, "after the session jump")

    c = wire()
    try:
        c.send({"ViewCreate": {"name": "mv2"}})
        other = None
        for m in c.drain(0.8):
            if name_of(m) == "ViewCreated":
                other = only(m, "ViewCreated")["id"]
        c.send({"ViewAddCells": {"id": other, "cells": [["Local", ids(tabs(t)[0])[1]]]}})
        c.drain(0.8)
    finally:
        c.close()
    enter_view(t)
    view_ready(t)
    t.prefix(b"m", 0.8)
    check(enter_view(t, "mv2"), "fixture: entered the second View")
    check("[NORMAL]" in bar(t), "entering another View: the bar reads [NORMAL]", repr(bar(t)))
    marker(t, "vx_other", 1.2)
    one_receiver("in the other View", "vx_other")
    rearms(t, "in the other View")
    c = wire()
    c.send({"ViewDelete": {"id": other}})
    c.drain(0.6)
    c.close()
    t.pump(1.5)

    enter_view(t)
    view_ready(t)
    t.prefix(b"m", 0.8)
    check("[MIRROR" in bar(t), "armed in the View before it is deleted", repr(bar(t)))
    c = wire()
    c.send({"ViewDelete": {"id": FIX.view_id}})
    c.drain(0.6)
    c.close()
    t.pump(1.5)
    check("[NORMAL]" in bar(t), "the View deleted by another client: the bar reads [NORMAL]",
          repr(bar(t)))
    marker(t, "vx_deleted", 1.2)
    one_receiver("after the View was deleted", "vx_deleted")
    rearms(t, "after the View was deleted")
    FIX.view_id = None
    ensure_view(t)


def section_view_session_visible(t):
    print("view_session_visible")
    ensure_view(t)
    enter_view(t)
    view_ready(t)
    w = wire()
    try:
        w.send({"Attach": {"session_name": "main"}})
        w.send({"Resize": {"cols": COLS, "rows": ROWS}})
        w.send({"Command": {"TabGoto": 1}})
        w.drain(1.0)
        w.send({"ViewSetFocus": {"id": FIX.view_id, "cell_id": FIX.cells[("Local", FIX.b)]}})
        w.drain(1.0)
        t.pump(1.0)
        check(t.has("Active in"), "fixture: the tab-2 cell shows the Active in placeholder")
        marker(t, "vsv_unarmed", 1.2)
        check(marks("vsv_unarmed") == {}, "unarmed, focused input to that cell is suppressed",
              f"got {marks('vsv_unarmed')}")
        t.prefix(b"m", 0.8)
        marker(t, "vsv_armed", 1.5)
        got = marks("vsv_armed")
        check(got == FIX.expected(), "armed, every cell's pane receives, the placeholder's "
              "included", f"got {got}")
        t.prefix(b"m", 0.8)
        w.send({"Command": {"TabGoto": 0}})
        w.drain(0.6)
    finally:
        w.close()
    t.prefix(b"wq", 1.5)


def section_view_zoom(t):
    print("view_zoom")
    ensure_view(t)
    enter_view(t)
    view_ready(t)
    t.prefix(b"m", 0.8)
    check("[MIRROR" in bar(t), "armed in the View", repr(bar(t)))
    w = wire()
    try:
        for mode in ("fullscreen", "float"):
            w.send({"ViewToggleZoom": {"id": FIX.view_id, "mode": mode}})
            w.drain(0.8)
            t.pump(1.0)
            word = f"vz_{mode}"
            marker(t, word, 1.5)
            got = marks(word)
            check(got == FIX.expected(), f"under a {mode} zoom every cell's pane receives",
                  f"got {got}")
            check("[MIRROR" in bar(t), f"the {mode} zoom keeps mirror on", repr(bar(t)))
            w.send({"ViewToggleZoom": {"id": FIX.view_id, "mode": mode}})
            w.drain(0.8)
    finally:
        w.close()
    t.prefix(b"m", 0.8)
    t.prefix(b"wq", 1.5)


def tagged_files(prefix):
    """{(tag, pane_id): content} of every `<prefix><tag>-<pane>` file."""
    out = {}
    for name in os.listdir(OUT):
        m = re.fullmatch(re.escape(prefix) + r"([LR])-(\d+)", name)
        if m:
            with open(f"{OUT}/{name}") as f:
                out[(m.group(1), int(m.group(2)))] = f.read()
    return out


def section_view_paste(t):
    print("view_paste")
    ensure_view(t)
    enter_view(t)
    view_ready(t)
    on = ("Local", FIX.a)
    order = [("Local", FIX.a), ("Local", FIX.b), ("R", FIX.remote_pane)]
    w = wire()
    try:
        for label, prefix, focus_on in (("ON cell focused", "vp1-", on),
                                        ("remote OFF cell focused", "vp2-", order[2])):
            for key in order:
                w.send({"ViewSetFocus": {"id": FIX.view_id, "cell_id": FIX.cells[key]}})
                w.drain(0.5)
                t.pump(0.3)
                mode = "h" if key == on else "l"
                t.send(f"printf '\\033[?2004{mode}'; cat -v > \"$OUT/{prefix}$MIRTAG-$REMUX_PANE\"\r", 0.8)
            w.send({"ViewSetFocus": {"id": FIX.view_id, "cell_id": FIX.cells[focus_on]}})
            w.drain(0.5)
            t.pump(1.0)
            t.prefix(b"m", 0.8)
            check("[MIRROR" in bar(t), f"{label}: armed", repr(bar(t)))
            t.send(b"\x1b[200~PASTE:v\x1b[201~", 1.0)
            t.send(b"\r", 0.6)
            t.send(b"\x04", 1.0)
            t.prefix(b"m", 0.8)
            want = {("L", FIX.a): "^[[200~PASTE:v^[[201~\n", ("L", FIX.b): "PASTE:v\n",
                    ("R", FIX.remote_pane): "PASTE:v\n"}
            got = tagged_files(prefix)
            check(got == want, f"{label}: wrapped in the ON pane only, bare in both OFF panes",
                  f"got {got}")
    finally:
        w.close()
    t.prefix(b"wq", 1.5)


def section_alt_i(t):
    print("alt_i")
    tab1, _ = tabs(t)
    arm(t, "alt_i: Prefix m to start the cats")
    t.send("cat -v >> \"$OUT/ai-$MIRTAG-$REMUX_PANE\"\r", 0.8)
    disarm(t, "alt_i: Prefix m")
    t.send(b"\x1bi", 0.8)
    check("[MIRROR" in bar(t), "Alt-i arms: the bar reads [MIRROR N]", repr(bar(t)))
    t.send("M1\r", 0.6)
    t.send(b"\x1bi", 0.8)
    check("[NORMAL]" in bar(t), "Alt-i again disarms: the bar reads [NORMAL]", repr(bar(t)))
    t.send("M2\r", 0.6)
    t.send(b"\x1bI", 0.6)
    t.send(b"\r", 0.6)
    arm(t, "alt_i: Prefix m to end the cats")
    t.send(b"\x04", 0.8)
    disarm(t, "alt_i")
    want = {p: "M1\n" for p in ids(tab1)}
    for p in focused(tab1):
        want[p] = "M1\nM2\n^[I\n"
    got = files("ai-")
    check(got == want, "Alt-i toggled and reached no pane; Alt-I reached the focused pane",
          f"got {got}")

    ensure_view(t)
    enter_view(t)
    view_ready(t)
    t.send(b"\x1bi", 0.8)
    check("[MIRROR" in bar(t), "in a View Alt-i arms", repr(bar(t)))
    t.send(b"\x1bi", 0.8)
    check("[NORMAL]" in bar(t), "in a View Alt-i disarms", repr(bar(t)))
    t.prefix(b"wq", 1.5)


MIRROR_RED = "f38ba8"
OVERRIDE = "00ff7f"


def chip_bg(t):
    """The background of the `[MIRROR N]` chip on the bottom row, or None."""
    row = t.rows_text()[-1]
    x = row.find("[MIRROR")
    if x < 0:
        return None
    return t.screen.buffer[t.rows - 1][x + 1].bg


def section_colour(t):
    print("colour")
    arm(t, "colour")
    check(chip_bg(t) == MIRROR_RED, "on a tab the chip is the default red",
          f"bg={chip_bg(t)!r}")
    disarm(t, "colour")
    ensure_view(t)
    enter_view(t)
    view_ready(t)
    t.prefix(b"m", 0.8)
    check(chip_bg(t) == MIRROR_RED, "in a View the chip is the default red",
          f"bg={chip_bg(t)!r}")
    t.prefix(b"m", 0.8)
    t.prefix(b"wq", 1.5)

    own_dir = run_dir("rmx-mirror-c")
    o = Tui(own_dir, cols=COLS, rows=ROWS,
            config=f'[appearance.theme]\nmode_mirror_bg = "#{OVERRIDE}"\n')
    o.start()
    try:
        o.pump(1.5)
        o.prefix(b"m", 0.8)
        check(chip_bg(o) == OVERRIDE, "with mode_mirror_bg set, the tab chip takes it",
              f"bg={chip_bg(o)!r}")
        o.prefix(b"m", 0.8)
        sock = f"{own_dir}/run/remux.sock"
        c = wire(sock)
        try:
            c.send("ListSessionTree")
            pane = None
            for m in c.drain(0.8):
                if name_of(m) == "SessionTree":
                    pane = only(m, "SessionTree")["unfiled"][0]["tabs"][0]["panes"][0]["id"]
            c.send({"ViewCreate": {"name": "cv"}})
            vid = None
            for m in c.drain(0.8):
                if name_of(m) == "ViewCreated":
                    vid = only(m, "ViewCreated")["id"]
            c.send({"ViewAddCells": {"id": vid, "cells": [["Local", pane]]}})
            c.drain(0.8)
        finally:
            c.close()
        check(enter_view(o, "cv"), "fixture: entered the override client's View")
        o.prefix(b"m", 0.8)
        check(chip_bg(o) == OVERRIDE, "with mode_mirror_bg set, the View chip takes it",
              f"bg={chip_bg(o)!r}")
        o.prefix(b"m", 0.8)
        check(o.alive(), "the override client is alive")
    finally:
        o.kill()
    check("panicked at" not in o.log("server") and "panicked at" not in o.log("client"),
          "no panic in the override run's logs")


def bracketed(text):
    return b"\x1b[200~" + text.encode() + b"\x1b[201~"


def section_paste_modes(t):
    print("paste_modes")
    tab1, _ = tabs(t)
    arm(t, "paste_modes")
    t.send("cat -v > \"$OUT/pm-$MIRTAG-$REMUX_PANE\"\r", 0.8)
    t.prefix(b"v", 0.8)
    check("[VISUAL]" in bar(t), "fixture: Visual mode", repr(bar(t)))
    t.send(bracketed("PV"), 0.8)
    t.send(b"\x1b", 0.8)
    check("[MIRROR" in bar(t), "after Visual the bar reads [MIRROR N] again", repr(bar(t)))
    t.send(b"\r", 0.6)
    t.prefix(b"pr", 0.8)
    check(t.has("Rename"), "fixture: the rename prompt is up")
    t.send(bracketed("PR"), 0.8)
    t.send(b"\x1b", 0.8)
    t.send(b"\r", 0.6)
    t.send(b"\x04", 0.8)
    disarm(t, "paste_modes")
    want = {p: "\n\n" for p in ids(tab1)}
    for p in focused(tab1):
        want[p] = "PV\nPR\n"
    got = files("pm-")
    check(got == want, "a paste in Visual or into a prompt reaches the focused pane alone",
          f"got {got}")

    ensure_view(t)
    enter_view(t)
    view_ready(t)
    t.prefix(b"m", 0.8)
    t.prefix(b"wr", 0.8)
    check(t.has("Rename") or t.has("rename"), "fixture: the View-rename prompt is up")
    t.send(bracketed("printf 'MIR:%s\\n' vrp >> \"$OUT/$MIRTAG-$REMUX_PANE\""), 0.8)
    t.send(b"\x1b", 0.8)
    t.send(b"\r", 1.2)
    got = marks("vrp")
    check(len(got) == 1 and list(got.values()) == [1],
          "in a View, a paste into a prompt reaches the focused cell's pane alone", f"got {got}")
    t.prefix(b"m", 0.8)
    t.prefix(b"wq", 1.5)


def section_paste_inject(t):
    print("paste_inject")
    tab1, _ = tabs(t)
    t.send("printf '\\033[?2004h'; cat -v > \"$OUT/pj-$MIRTAG-$REMUX_PANE\"\r", 0.8)
    t.send(bracketed("A\u009b201~B"), 0.8)
    t.send(b"\r", 0.5)
    t.send(b"\x04", 0.8)
    got = files("pj-")
    want = {p: "^[[200~AB^[[201~\n" for p in focused(tab1)}
    check(got == want, "unarmed, a pasted C1 end marker is stripped and the paste wrapped",
          f"got {got}")


def section_tab_to_view(t):
    print("tab_to_view")
    ensure_view(t)
    # View focus is shared server state that outlives the visit, and view_paste
    # leaves it on the remote cell.
    w = wire()
    try:
        w.send({"ViewSetFocus": {"id": FIX.view_id, "cell_id": FIX.cells[("Local", FIX.a)]}})
        w.drain(0.5)
    finally:
        w.close()
    enter_view(t)
    view_ready(t)
    t.send("cat -v > \"$OUT/tv-$MIRTAG-$REMUX_PANE\"\r", 0.8)
    t.prefix(b"wq", 1.5)
    arm(t, "tab_to_view")
    enter_view(t)
    view_ready(t)
    check("[NORMAL]" in bar(t), "entering a View ends mirror: the View bar reads [NORMAL]",
          repr(bar(t)))
    t.send(b"\x1b", 0.4)
    t.send(b"\r", 0.6)
    t.send(b"\x04", 0.8)
    got = tagged_files("tv-")
    check(got == {("L", FIX.a): "^[\n"}, "the next Esc reaches the focused cell as ^[",
          f"got {got}")
    marker(t, "tv_one", 1.2)
    got = marks("tv_one")
    check(got == {("L", FIX.a): 1}, "the next marker reaches one pane", f"got {got}")
    t.prefix(b"wq", 1.5)


def section_remote_tab(t):
    print("remote_tab")
    ensure_view(t)
    enter_view(t)
    view_ready(t)
    t.prefix(b"wq", 1.5)
    check(switch_to(t, lambda r: "rbox" in r, "remote session rbox"),
          "fixture: the switcher reached the remote session")
    t.pump(1.0)
    check("rbox" in bar(t), "fixture: the remote session is in front", repr(bar(t)))
    arm(t, "remote_tab")
    marker(t, "rtab", 1.5)
    got = marks("rtab")
    want = {("R", p): 1 for p in FIX.remote_panes}
    check(got == want, "armed on the remote, a marker reaches both remote panes", f"got {got}")
    t.send("cat -v > \"$OUT/rp-$MIRTAG-$REMUX_PANE\"\r", 0.8)
    t.send(bracketed("RP"), 0.8)
    t.send(b"\r\x04", 1.0)
    got = tagged_files("rp-")
    check(got == {("R", p): "RP\n" for p in FIX.remote_panes},
          "armed on the remote, a paste reaches both remote panes", f"got {got}")
    check(switch_to(t, lambda r: r.split()[:1] == ["main"] or r.startswith("main"), "main"),
          "fixture: back to the local session")
    check("[NORMAL]" in bar(t) and "main" in bar(t), "back on the local session: [NORMAL]",
          repr(bar(t)))
    switch_to(t, lambda r: "rbox" in r, "remote session rbox")
    t.pump(1.0)
    arm(t, "remote_tab again")
    kill_relays()
    t.pump(3.0)
    check("[MIRROR" not in bar(t), "the relay killed: the bar no longer reads [MIRROR N]",
          repr(bar(t)))
    check(t.alive(), "the client survived the dropped remote")
    check("connection closed" in t.log("client") or "scope left" in t.log("client"),
          "the client ended mirror on the dropped connection")
    FIX.view_id = None


def section_palette(t):
    print("palette")
    tab1, _ = tabs(t)
    arm(t, "palette")
    t.send("cat -v > \"$OUT/pl-$MIRTAG-$REMUX_PANE\"\r", 0.8)
    t.prefix(b":", 0.8)
    check(t.has("Command Palette"), "fixture: the palette is open")
    t.send("zz", 0.6)
    t.send(b"\x1b", 0.8)
    check("[MIRROR" in bar(t), "closing the palette keeps mirror", repr(bar(t)))
    t.send(b"\r", 0.6)
    t.send(b"\x04", 0.8)
    disarm(t, "palette")
    got = files("pl-")
    check(got == {p: "\n" for p in ids(tab1)}, "nothing typed into the palette reached a pane",
          f"got {got}")


def section_view_sendkey(t):
    print("view_sendkey")
    ensure_view(t)
    enter_view(t)
    view_ready(t)
    t.prefix(b"m", 0.8)
    t.send("cat -v > \"$OUT/vk-$MIRTAG-$REMUX_PANE\"\r", 1.0)
    t.prefix(b"a", 0.8)
    t.send(b"\r", 0.8)
    t.send(b"\x04", 1.0)
    t.prefix(b"m", 0.8)
    got = tagged_files("vk-")
    want = {k: "^A\n" for k in FIX.expected()}
    check(got == want, "armed in a View, Prefix a puts ^A in every cell's pane", f"got {got}")
    t.prefix(b"wq", 1.5)


def section_view_cells(t):
    print("view_cells")
    ensure_view(t)
    enter_view(t)
    view_ready(t)
    t.prefix(b"m", 0.8)
    extra = ids(tabs(t)[0])[1]
    w = wire()
    try:
        w.send({"ViewAddCells": {"id": FIX.view_id, "cells": [["Local", extra]]}})
        w.drain(0.6)
        t.pump(1.5)
        view_ready(t)
        check("[MIRROR 4]" in bar(t), "a cell added on another pane: the label counts 4",
              repr(bar(t)))
        w.send({"ViewRemoveCell": {"id": FIX.view_id, "cell_id": FIX.cells[("Local", FIX.b)]}})
        w.drain(0.6)
    finally:
        w.close()
    t.pump(1.5)
    view_ready(t)
    check("[MIRROR 3]" in bar(t), "after one cell added and another removed the label still "
          "counts 3 distinct panes", repr(bar(t)))
    marker(t, "vcells", 1.5)
    got = marks("vcells")
    want = {("L", FIX.a): 1, ("L", extra): 1, ("R", FIX.remote_pane): 1}
    check(got == want, "the marker follows the new cells: the added one in, the removed one out",
          f"got {got}")
    t.prefix(b"m", 0.8)
    t.prefix(b"wq", 1.5)
    c = wire()
    c.send({"ViewDelete": {"id": FIX.view_id}})
    c.drain(0.6)
    c.close()
    FIX.view_id = None


def section_alive(t):
    print("alive")
    check(t.alive(), "the client is alive")


SECTIONS = {
    "tab": section_tab,
    "sentence": section_sentence,
    "toggle": section_toggle,
    "added_pane": section_added_pane,
    "hidden": section_hidden,
    "chord": section_chord,
    "tab_switch": section_tab_switch,
    "second_client": section_second_client,
    "session_switch": section_session_switch,
    "popup": section_popup,
    "esc": section_esc,
    "bindings": section_bindings,
    "paste": section_paste,
    "sendkey": section_sendkey,
    "paneclear": section_paneclear,
    "mouse": section_mouse,
    "view": section_view,
    "view_exit": section_view_exit,
    "view_session_visible": section_view_session_visible,
    "view_zoom": section_view_zoom,
    "view_paste": section_view_paste,
    "alt_i": section_alt_i,
    "colour": section_colour,
    "paste_modes": section_paste_modes,
    "paste_inject": section_paste_inject,
    "tab_to_view": section_tab_to_view,
    "palette": section_palette,
    "view_sendkey": section_view_sendkey,
    "view_cells": section_view_cells,
    "remote_tab": section_remote_tab,
    "alive": section_alive,
}


def main():
    wanted = [a for a in sys.argv[1:] if not a.startswith("-")] or list(SECTIONS)
    unknown = [w for w in wanted if w not in SECTIONS]
    if unknown:
        raise SystemExit(f"unknown section(s): {unknown}; known: {list(SECTIONS)}")
    t = Tui(RUNDIR, cols=COLS, rows=ROWS, config=CONFIG,
            extra_env={"OUT": OUT, "MIRTAG": "L",
                       "PATH": f"{SHIM_DIR}:" + os.environ.get("PATH", "")})
    t.start()
    os.makedirs(OUT, exist_ok=True)
    try:
        setup(t)
        for name in wanted:
            SECTIONS[name](t)
    finally:
        t.kill()
        if FIX.remote is not None:
            FIX.remote.kill()
    for which in ("server", "client"):
        check("panicked at" not in t.log(which), f"no panic in {which}.log")
    if FIX.remote is not None:
        check("panicked at" not in FIX.remote.log(), "no panic in the remote's server.log")
    if FAILS:
        print(f"\nFAILED: {len(FAILS)}: {FAILS}")
        sys.exit(1)
    print("\nOK")


if __name__ == "__main__":
    main()
