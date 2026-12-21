"""The geometry `master_left` and `master_right` must have, for the frame and
the PTY harness (`layout_master_sides.py` in both directories).

Every pane runs `CELL`: it writes its `stty size` to a file named for the pane
and prints the marker `M<pane>.` at its top-left corner, both again after each
size change. A pane's rectangle is then what its own program was given, placed
where its own output is painted. The script is never typed, so no echo can
hold a marker.
"""
import math
import os
import re

CELL = r"""#!/bin/sh
last=
while :; do
    s=$(stty size)
    if [ "$s" != "$last" ]; then
        printf '\033[2J\033[HM%s.' "$REMUX_PANE"
        printf '%s\n' "$s" > "$1/size-$REMUX_PANE.tmp"
        mv "$1/size-$REMUX_PANE.tmp" "$1/size-$REMUX_PANE"
        last=$s
    fi
    sleep 0.1
done
"""
MARKER = re.compile(r"M(\d+)\.")


def install_cell(directory):
    """Write the script into `directory`; returns the line that runs it."""
    path = f"{directory}/cell.sh"
    with open(path, "w") as f:
        f.write(CELL)
    return f"exec sh {path} {directory}\n"


def forget_sizes(directory):
    for name in os.listdir(directory):
        if name.startswith("size-"):
            os.unlink(f"{directory}/{name}")


def rects(rows, directory, panes, frame):
    """{pane: (x, y, width, height)}, borders included. `frame` is the cells a
    border takes from a pane on each axis. A pane whose marker is not on screen
    exactly once, or that reported no size, is left out."""
    seen = {}
    for y, row in enumerate(rows):
        for m in MARKER.finditer(row):
            seen.setdefault(int(m.group(1)), []).append((m.start(), y))
    out = {}
    for pane in panes:
        at = seen.get(pane, [])
        try:
            with open(f"{directory}/size-{pane}") as f:
                height, width = (int(v) for v in f.read().split())
        except (FileNotFoundError, ValueError):
            continue
        if len(at) == 1:
            x, y = at[0]
            out[pane] = (x - frame // 2, y - frame // 2, width + frame, height + frame)
    return out


def side_problem(got, area, side, master, column):
    """"" when `got` is the `side` ("left" or "right") layout over `area`
    (width, height) with `master` in the slot and `column` top to bottom, else
    what differs."""
    width, height = area
    if set(got) != {master, *column}:
        return f"panes {sorted(got)}, wanted {sorted([master, *column])}"
    master_width = math.floor(0.6 * width + 0.5)
    left = side == "left"
    want = (0 if left else width - master_width, 0, master_width, height)
    if got[master] != want:
        return f"master {master} is {got[master]}, wanted {want}"
    y, heights = 0, []
    for pane in column:
        px, py, pw, ph = got[pane]
        if (px, py, pw) != (master_width if left else 0, y, width - master_width):
            return f"column pane {pane} is {got[pane]}, wanted to start at row {y}: {got}"
        heights.append(ph)
        y += ph
    if y != height or max(heights) - min(heights) > 1:
        return f"column heights {heights} do not share {height} rows"
    return ""


def swapped(master, column, mover, other):
    """`(master, column)` after `mover` and `other` trade places."""
    trade = {mover: other, other: mover}
    return trade.get(master, master), [trade.get(p, p) for p in column]
