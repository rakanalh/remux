#!/usr/bin/env python3
"""A config's keybinding warnings are logged once per load, and only when due.

`[keybindings.command]` is one table read by two parsers: the which-key tree
(bare keys such as `y`, `Left`, `leader`, `_label`, groups) and the modifier
shortcuts (`Alt-y`, `Shift-Left`). A key one of them takes must draw no warning
from the other, and a key neither takes (`Shift-a`) is warned about once per
load, however many places read the bindings.

  1  startup with that config: client.log and server.log hold no warning for
     `y`, `Left`, `leader`, `_label` or the group `t`; `Shift-a` is warned about
     exactly once; the deprecated `[keybindings.normal]` notice appears once;
  2  the bare root key really is bound: `Prefix y` sends `TabNew`;
  3  a reload (the config rewritten) logs the `Shift-a` warning once more, so
     each load warns once, not each consumer.

Run from the repo root:  python3 tests/pty/keybinding_warnings.py
"""
import os
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from pty_harness import Tui  # noqa: E402
from rundirs import run_dir  # noqa: E402

RUNDIR = run_dir("rmxkeywarn")
CONFIG = """
[keybindings.normal]
w = "Redraw"

[keybindings.command]
leader = "Ctrl-a"
y = "TabNew; EnterNormal"
Left = "PaneFocusLeft; EnterNormal"
"Alt-y" = "Redraw"
"Shift-a" = "Redraw"

[keybindings.command.t]
_label = "Tab"
n = "TabNew; EnterNormal"
"""
BAD = "shortcut binding 'Shift-a'"
DEPRECATED = "[keybindings.normal] is deprecated"

fails = []


def check(cond, label):
    print(("PASS  " if cond else "FAIL  ") + label)
    if not cond:
        fails.append(label)


def warnings(text):
    return [line for line in text.splitlines() if "shortcut binding '" in line]


def main():
    t = Tui(RUNDIR, cols=100, rows=30, config=CONFIG).start()
    try:
        t.pump(1.5)
        client, server = t.log("client"), t.log("server")
        check("run_client_loop" in client, "the client logged its startup (the probe reads the right file)")
        lines = warnings(client)
        for key in ("y", "Left", "leader", "_label", "t"):
            check(not any(f"'{key}'" in w for w in lines), f"no shortcut warning for '{key}'")
        check(sum(BAD in w for w in lines) == 1,
              f"'Shift-a' is warned about exactly once ({sum(BAD in w for w in lines)})")
        check(client.count(DEPRECATED) == 1,
              f"the [keybindings.normal] notice appears once ({client.count(DEPRECATED)})")
        check(warnings(server) == [], f"server.log holds no shortcut warning ({warnings(server)})")

        tabs = t.log("server").count("TabNew")
        t.prefix(b"y", 1.0)
        check(t.log("server").count("TabNew") > tabs, "Prefix y, a bare root key, sends TabNew")

        with open(f"{RUNDIR}/config/remux/config.toml", "a") as f:
            f.write("\n# reload\n")
        deadline = time.time() + 6
        while time.time() < deadline and "client: config reloaded" not in t.log("client"):
            t.pump(0.3)
        t.pump(0.5)
        client = t.log("client")
        n = sum(BAD in w for w in warnings(client))
        check(n == 2, f"after one reload 'Shift-a' has been warned about twice in all ({n})")

        check(t.alive(), "the client is alive")
        check("panicked at" not in t.log("client") + t.log("server"), "no panic in either log")
    finally:
        t.kill()
    if fails:
        print(f"\n{len(fails)} FAILED")
        sys.exit(1)
    print("\nALL PASS")


if __name__ == "__main__":
    main()
