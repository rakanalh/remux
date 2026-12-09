#!/usr/bin/env python3
"""Mouse input forwarded to an agent is not the agent working (frame harness).

An agent that tracks the mouse (Claude Code does) repaints on every wheel notch.
That output used to make the pane read `Working` for as long as a person
scrolled, and the client's notifier then reported a finished task once they
stopped. The server now leaves output that answers a mouse event it forwarded
out of the classifier's clock (`agents::output_is_work`).

A stand-in `claude` reads its PTY in raw mode and prints one line per chunk it
reads, and writes how many chunks it has read to a file. Every case first waits
for the pane to be listed `Idle`, then drives input for several seconds while
collecting every `AgentList` push:

  1. session wheel (`MouseScroll`) to an SGR-tracking agent: never `Working`;
  2. View-cell wheel (`ScrollPane` from a subscribed, unattached client):
     never `Working`;
  3. clicks (`MouseClick` press and release): never `Working`;
  4. wheel on the alternate screen with no mouse mode (the arrow-key
     fallback): never `Working`;
  5. CONTROL, typed keys to the same stand-in: `Working`, because output after
     a typed key is real work and so that cases 1-4 can fail;
  6. CONTROL, the stand-in printing on its own with no input: `Working`.

Cases 1-4 also prove the input REACHED the stand-in, from its chunk count and
from the server's own `->app` / `->alt-arrows` log lines, because "never
Working" is satisfied perfectly by a wheel that never arrived.

Run: python3 tests/frame/scroll_not_work.py
"""
import os
import shutil
import stat
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
from harness import Client, Server, name_of  # noqa: E402
from rundirs import run_dir  # noqa: E402

RUNDIR = os.environ.get("RMX_RUNDIR") or run_dir("rmx-scrollwork")
# Outside the run dir, because `Server.start` wipes it.
BINDIR = RUNDIR + "-bin"
OUT = RUNDIR + "-out"
FAILURES = []

# `comm` of a `#!` script is the script's basename, so the pane's foreground
# group reads `claude`. Raw mode makes each `dd` return one chunk as it arrives.
# A `q` chunk ends it, which no mouse report or arrow key contains.
AGENT = r"""#!/bin/sh
mode=$1
count=$2
case "$mode" in
  mouse) printf '\033[?1000h\033[?1006h' ;;
  alt) printf '\033[?1049h' ;;
  talk)
    i=0
    while [ $i -lt 40 ]; do printf 'talking %d\n' $i; i=$((i+1)); sleep 0.1; done
    printf '0' > "$count"
    exec sleep 600
    ;;
esac
printf 'agent ready\r\n'
stty raw -echo
n=0
while :; do
  chunk=$(dd bs=256 count=1 2>/dev/null | od -An -c | tr -d ' \n')
  if [ "$chunk" = "q" ]; then break; fi
  n=$((n+1))
  printf 'got %d\r\n' "$n"
  printf '%d' "$n" > "$count"
done
stty sane
printf '\033[?1000l\033[?1006l\033[?1049l'
"""

CONFIG = """
[agents]
commands = ["claude"]
working_ms = 500
"""

COLS, ROWS = 100, 30
DRIVE_SECS = 4.0
INTERVAL = 0.08


def check(cond, msg):
    print(f"  {'PASS' if cond else 'FAIL'}  {msg}")
    if not cond:
        FAILURES.append(msg)


def write_bin():
    shutil.rmtree(BINDIR, ignore_errors=True)
    shutil.rmtree(OUT, ignore_errors=True)
    os.makedirs(BINDIR)
    os.makedirs(OUT)
    p = f"{BINDIR}/claude"
    with open(p, "w") as f:
        f.write(AGENT)
    os.chmod(p, os.stat(p).st_mode | stat.S_IEXEC | stat.S_IXGRP | stat.S_IXOTH)
    os.environ["PATH"] = BINDIR + ":" + os.environ["PATH"]


def agent_lists(msgs):
    return [m["AgentList"]["agents"] for m in msgs if name_of(m) == "AgentList"]


def state_of(agents, pane):
    for a in agents:
        if a["pane_id"] == pane and a["command"] == "claude":
            return a["state"]
    return None


def wait_state(c, pane, want, timeout=8.0):
    """Drain until the newest `AgentList` lists `pane` as `want`."""
    end = time.time() + timeout
    last = None
    while time.time() < end:
        for ags in agent_lists(c.drain(0.2)):
            last = state_of(ags, pane)
        if last == want:
            return True
    return False


def chunks(name):
    try:
        with open(f"{OUT}/{name}") as f:
            return int(f.read().strip() or 0)
    except (FileNotFoundError, ValueError):
        return 0


def drive(c, send_one):
    """Call `send_one` every INTERVAL for DRIVE_SECS, then for one more second
    keep collecting. Returns every state the pane was listed in."""
    seen = []
    end = time.time() + DRIVE_SECS
    i = 0
    while time.time() < end:
        send_one(i)
        i += 1
        seen += agent_lists(c.drain(INTERVAL))
    seen += agent_lists(c.drain(1.0))
    return seen, i


def start_agent(c, pane, mode, name):
    c.send({"Input": {"data": list(f"claude {mode} {OUT}/{name}\n".encode())}})
    return wait_state(c, pane, "Idle")


def stop_agent(c, pane):
    c.send({"Input": {"data": list(b"q")}})
    time.sleep(0.5)
    c.send({"Input": {"data": list(b"clear\n")}})
    end = time.time() + 6.0
    while time.time() < end:
        for ags in agent_lists(c.drain(0.2)):
            if state_of(ags, pane) is None:
                return True
    return False


def main():
    write_bin()
    srv = Server(RUNDIR).start(config=CONFIG)
    try:
        run(srv)
    except Exception as e:  # noqa: BLE001 -- the log checks below still run
        check(False, f"the run completed without an exception ({e!r})")
    finally:
        log = srv.log()
        srv.kill()
    check("panicked at" not in log, "no panic in the server log")
    print()
    if FAILURES:
        print(f"FAILED ({len(FAILURES)}): " + "; ".join(FAILURES))
        return 1
    print("scroll_not_work: all checks passed")
    return 0


def log_count(srv, needle):
    return srv.log().count(needle)


def run(srv):
    c = Client(srv.sock)
    c.hello()
    c.send({"CreateSession": {"name": "main", "folder": None}})
    c.send({"Attach": {"session_name": "main"}})
    c.send({"Resize": {"cols": COLS, "rows": ROWS}})
    c.drain(0.8)
    c.send("ListSessionTree")
    pane = None
    for m in c.drain(0.8):
        if name_of(m) == "SessionTree":
            tree = m["SessionTree"]
            for sess in tree["unfiled"] + [s for f in tree["folders"] for s in f["sessions"]]:
                if sess["name"] == "main":
                    pane = sess["tabs"][0]["panes"][0]["id"]
    if pane is None:
        raise RuntimeError("no pane in the session tree")
    c.send("SubscribeAgents")
    c.drain(0.5)

    # 1. Session wheel to an SGR-tracking agent.
    check(start_agent(c, pane, "mouse", "wheel"), "1 the stand-in is listed as claude, Idle")
    before = log_count(srv, "MouseScroll->app client_id=")
    seen, sent = drive(c, lambda i: c.send(
        {"MouseScroll": {"x": 10, "y": 5, "up": i % 2 == 0}}))
    got = chunks("wheel")
    states = {state_of(a, pane) for a in seen}
    forwarded = log_count(srv, "MouseScroll->app client_id=") - before
    check(got >= sent * 3 // 4, f"1 the wheel reached the stand-in ({got} chunks read, {sent} sent)")
    check(forwarded >= sent * 3 // 4, f"1 the server forwarded them as reports ({forwarded} log lines)")
    check(len(seen) > 0, f"1 AgentList pushes arrived while scrolling ({len(seen)})")
    check("Working" not in states, f"1 never Working while the wheel scrolled (states {states})")

    # 5. CONTROL on the same stand-in: typed keys make it print, and that IS work.
    seen, sent = drive(c, lambda i: c.send({"Input": {"data": list(b"x")}}))
    states = {state_of(a, pane) for a in seen}
    check("Working" in states, f"5 typed keys to the same stand-in read Working (states {states})")
    check(stop_agent(c, pane), "the mouse stand-in exited")

    # 2. View-cell wheel: a subscribed client that is not attached.
    check(start_agent(c, pane, "mouse", "view"), "2 the stand-in is listed as claude, Idle")
    v = Client(srv.sock)
    v.hello()
    v.send({"SubscribePane": {"pane_id": pane, "cols": COLS, "rows": ROWS - 1,
                              "size_demand": False}})
    v.drain(0.5)
    before = log_count(srv, "ScrollPane->app")

    def view_wheel(i):
        v.send({"ScrollPane": {"pane_id": pane, "up": i % 2 == 0, "lines": 3, "x": 8, "y": 4}})
        v.drain(0.0)

    seen, sent = drive(c, view_wheel)
    got = chunks("view")
    states = {state_of(a, pane) for a in seen}
    forwarded = log_count(srv, "ScrollPane->app") - before
    check(got >= sent * 3 // 4, f"2 the View wheel reached the stand-in ({got} chunks, {sent} sent)")
    check(forwarded >= sent * 3 // 4, f"2 the server forwarded them as reports ({forwarded})")
    check("Working" not in states, f"2 never Working while a View cell scrolled (states {states})")
    v.send({"UnsubscribePane": {"pane_id": pane}})
    v.close()

    # 3. Clicks: press and release, alternating, at one cell.
    before = log_count(srv, "mouse->app pane_id=")
    read_before = chunks("view")
    seen, sent = drive(c, lambda i: c.send(
        {"MouseClick": {"x": 10, "y": 5, "release": i % 2 == 1}}))
    states = {state_of(a, pane) for a in seen}
    got = chunks("view") - read_before
    check(got >= sent * 3 // 4, f"3 the clicks reached the stand-in ({got} chunks, {sent} sent)")
    forwarded = log_count(srv, "mouse->app pane_id=") - before
    check(forwarded >= sent * 3 // 4, f"3 the clicks were forwarded as reports ({forwarded}, {sent} sent)")
    check("Working" not in states, f"3 never Working while clicking (states {states})")
    check(stop_agent(c, pane), "the View stand-in exited")

    # 4. Alternate screen, no mouse mode: the wheel becomes arrow keys.
    check(start_agent(c, pane, "alt", "alt"), "4 the alt-screen stand-in is listed Idle")
    before = log_count(srv, "MouseScroll->alt-arrows")
    seen, sent = drive(c, lambda i: c.send(
        {"MouseScroll": {"x": 10, "y": 5, "up": i % 2 == 0}}))
    got = chunks("alt")
    states = {state_of(a, pane) for a in seen}
    forwarded = log_count(srv, "MouseScroll->alt-arrows") - before
    check(got >= sent * 3 // 4, f"4 the arrows reached the stand-in ({got} chunks, {sent} sent)")
    check(forwarded >= sent * 3 // 4, f"4 the server sent them as arrows ({forwarded})")
    check("Working" not in states, f"4 never Working while the wheel sent arrows (states {states})")
    check(stop_agent(c, pane), "the alt-screen stand-in exited")

    # 6. CONTROL: printing on its own, with no input at all.
    c.send({"Input": {"data": list(f"claude talk {OUT}/talk\n".encode())}})
    seen, _ = drive(c, lambda i: None)
    states = {state_of(a, pane) for a in seen}
    check("Working" in states, f"6 output with no input reads Working (states {states})")


if __name__ == "__main__":
    sys.exit(main())
