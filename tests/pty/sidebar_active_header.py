#!/usr/bin/env python3
"""The panel a sidebar returns to keeps its lit header after the keyboard leaves.

A sidebar stacks a `placeholder` panel over a `sessions` panel. For each style:

  0. At launch the top panel's header is lit but its marker reads idle.
  1. Alt+h enters the sidebar on the top panel.
  2. Alt+j walks to the sessions panel: its header is lit, its selected row's
     name is in the bright selected colour.
  3. Alt+l leaves to the content, proven by a marker the shell assembles.
  4. The sessions header is STILL lit and the placeholder's is not.
  5. The selection band is still drawn, but its name is no longer bright, so
     the "keys go here" cue stays tied to the keyboard.
  6. Alt+h re-enters on the sessions panel.

Every colour the assertions read is pinned in the config to a value nothing
else on screen uses, so a match can only come from the role under test.

Run: python3 tests/pty/sidebar_active_header.py
"""
import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from pty_harness import BIN, Tui  # noqa: E402
sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
from rundirs import run_dir  # noqa: E402

RUNDIR = run_dir("rmx-sbah")
COLS, ROWS = 100, 30
SIDEBAR_W = 30

HEADER_ACTIVE_BG = "00aaff"
HEADER_BG = "102030"
NAME_SELECTED_FG = "ffaa00"
SELECTION_BG = "405060"

ALT_H, ALT_J, ALT_L = b"\x1bh", b"\x1bj", b"\x1bl"
MARKER_CMD = "printf 'RAN:%s\\n' {}\r"


def config(style):
    return f"""
[appearance.theme]
sidebar_header_active_bg = "#{HEADER_ACTIVE_BG}"
sidebar_header_bg = "#{HEADER_BG}"
sidebar_name_selected_fg = "#{NAME_SELECTED_FG}"
sidebar_selection_bg = "#{SELECTION_BG}"

[[sidebar]]
edge = "left"
size = {SIDEBAR_W}
visible = true
style = "{style}"

  [[sidebar.panel]]
  plugin = "placeholder"
  weight = 1

  [[sidebar.panel]]
  plugin = "sessions"
  weight = 1
"""


def header(t, title):
    """(row, bar bg) of the panel header titled `title`, read one cell past the
    title so the sample is on the bar and not on a glyph."""
    for y, row in enumerate(t.cell_rows()):
        cells = row[:SIDEBAR_W]
        x = cells.find(title)
        if x < 0 or cells[:x].strip("│ ") or cells[x + len(title):].strip("│ "):
            continue
        return y, str(t.screen.buffer[y][x + len(title) + 1].bg)
    return None, None


def band_rows(t, y0):
    """Rows below `y0` that carry the selection band across the sidebar."""
    mid = SIDEBAR_W // 2
    return [y for y in range(y0 + 1, ROWS)
            if str(t.screen.buffer[y][mid].bg) == SELECTION_BG]


def bright_name(t, rows):
    return any(str(t.screen.buffer[y][x].fg) == NAME_SELECTED_FG
               for y in rows for x in range(SIDEBAR_W))


def placeholder_marker(t):
    for row in t.rows_text():
        cell = row[:SIDEBAR_W]
        if "focused" in cell:
            return "focused"
        if "idle" in cell:
            return "idle"
    return None


def run(style):
    fails = []

    def check(what, ok, detail=""):
        if not ok:
            fails.append(f"{style}: {what} {detail}".rstrip())

    t = Tui(RUNDIR, cols=COLS, rows=ROWS, config=config(style)).start()
    try:
        t.pump(1.0)
        check("launch: the placeholder reads idle", placeholder_marker(t) == "idle",
              repr(placeholder_marker(t)))

        t.send(ALT_H, 1.0)
        check("Alt+h enters the top panel", placeholder_marker(t) == "focused",
              repr(placeholder_marker(t)))

        t.send(ALT_J, 1.0)
        sy, sbg = header(t, "sessions")
        py, pbg = header(t, "placeholder")
        check("both headers are on screen", sy is not None and py is not None, f"{py} {sy}")
        if sy is None or py is None:
            t.dump(f"{style}: headers missing")
            return fails
        check("focused: the sessions header is lit", sbg == HEADER_ACTIVE_BG, sbg)
        check("focused: the placeholder header is dim", pbg == HEADER_BG, pbg)
        bands = band_rows(t, sy)
        check("focused: one selected row", len(bands) == 1, str(bands))
        check("focused: the selected name is bright", bright_name(t, bands))

        t.send(ALT_L, 1.0)
        t.send(MARKER_CMD.format("sbah"), 1.2)
        hits = [r for r in t.rows_text() if "RAN:sbah" in r[SIDEBAR_W:]]
        check("Alt+l hands the keyboard to the content", bool(hits))
        check("the placeholder reads idle", placeholder_marker(t) == "idle",
              repr(placeholder_marker(t)))

        sy, sbg = header(t, "sessions")
        py, pbg = header(t, "placeholder")
        check("unfocused: the sessions header is still lit", sbg == HEADER_ACTIVE_BG, sbg)
        check("unfocused: the placeholder header is dim", pbg == HEADER_BG, pbg)
        bands = band_rows(t, sy)
        check("unfocused: the selection band stays", len(bands) == 1, str(bands))
        check("unfocused: the selected name is not bright", not bright_name(t, bands))

        t.send(ALT_H, 1.0)
        sy, sbg = header(t, "sessions")
        check("re-entry lands on the sessions panel",
              placeholder_marker(t) == "idle" and bright_name(t, band_rows(t, sy)),
              repr(placeholder_marker(t)))

        check("the client is alive", t.alive())
        if fails:
            t.dump(style)
    finally:
        t.kill()
    for which in ("client", "server"):
        log = t.log(which)
        check(f"{which}.log has no panic", "panicked at" not in log)
    return fails


def main():
    if not os.path.exists(BIN):
        sys.exit(f"build first: {BIN} missing")
    fails = []
    for style in ("boxed", "flat"):
        got = run(style)
        print(("FAIL " if got else "PASS ") + style)
        fails += got
    for f in fails:
        print("  -", f)
    if fails:
        sys.exit(1)
    print("ALL PASS")


if __name__ == "__main__":
    main()
