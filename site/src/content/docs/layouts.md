---
title: Layouts
description: Bsp, Master, Master-left, Master-right, Monocle, Grid, Columns, Rows and Custom layouts, zoom and pane stacks.
---

Every tab has a layout mode that decides where its panes go. Eight are **automatic**: Remux arranges the panes for you and rearranges them whenever a pane opens or closes. The ninth, **Custom**, is whatever you built by hand with splits, moves and resizes. The current layout's name is shown on the status bar.

## Cycle layouts

| Action | Keys |
|---|---|
| Next layout | `Alt-Space` or `Ctrl-a Space` |
| Pick a layout from a list | `Alt-g` or `Ctrl-a L` |
| Promote the focused pane to master | `Alt-m` or `Ctrl-a p m` |

The cycle runs **Bsp → Master → Master-left → Master-right → Monocle → Grid → Columns → Rows** and back to Bsp. If the tab was in Custom when you started cycling, Remux remembers that arrangement: after the last automatic layout the cycle returns to it instead of wrapping to Bsp. That only happens while the tab still has exactly the panes the arrangement was made for; open or close a pane in between and the cycle stays automatic.

The layout switcher lists the same layouts the cycle visits, in cycle order, with the current one marked: the enabled automatic layouts, then Custom when the tab is in it or has a remembered arrangement. `j`/`k` move, `Enter` or `l` applies, `Esc` closes. The list comes from the server, so a layout turned off under `[layouts]` is never offered.

In a [View](/remux/views/) the switcher lists and switches the View's layout instead: the enabled automatic layouts, never Custom, since a View does not remember a manual arrangement once it leaves one. While the popup terminal is open the switcher opens with nothing to pick and says so, because the server does not change the layout under the popup. `Enter` then just closes it.

Cycling or switching a layout releases a zoomed pane.

## The automatic layouts

### Bsp

The default. Each pane splits the space left over by the previous one in half, alternating between side-by-side and top-and-bottom, so panes shrink as they spiral into the corner.

![Bsp layout](../../assets/screenshots/layout-bsp.png)

### Master

One **master** pane gets 60% of the width. With two panes the master sits on the left; with three or more it sits in the centre and the other panes alternate between a column on its left and a column on its right, sharing each column's height equally.

`Alt-m` (or `Ctrl-a p m`) makes the focused pane the master. In Master, Master-left or Master-right only the master changes. From any other layout the tab switches to Master, even when `[layouts]` turns Master off.

![Master layout](../../assets/screenshots/layout-master.png)

### Master-left

The master takes 60% of the width at full height on the **left**. All the other panes share one column on the right, in equal heights, top to bottom. A new pane joins the bottom of the column. With two panes it looks the same as Master. Its name in the config and on the status bar is `master_left`.

![Master-left layout](../../assets/screenshots/layout-master-left.png)

### Master-right

The mirror image of Master-left: the master is on the **right** and the column is on the left. Its name is `master_right`.

Switching between the three master layouts keeps the pane you made the master. Switching to any other layout forgets it, and the first pane is the master again.

![Master-right layout](../../assets/screenshots/layout-master-right.png)

### Monocle

One pane fills the whole tab; the others are stacked behind it. A strip across the top names every pane, and you move between them the way you move through a [stack](#pane-stacks): `Ctrl-a p ]` and `Ctrl-a p [`, or by clicking a name.

![Monocle layout](../../assets/screenshots/layout-monocle.png)

### Grid

Equal cells in a grid with `ceil(sqrt(n))` columns, filled row by row. When the last row is short, its cells are wider. Grid is also where a new [View](/remux/views/) starts.

![Grid layout](../../assets/screenshots/layout-grid.png)

### Columns

Every pane side by side, left to right, each the full height and an equal share of the width.

![Columns layout](../../assets/screenshots/layout-columns.png)

### Rows

Every pane stacked top to bottom, each the full width and an equal share of the height.

![Rows layout](../../assets/screenshots/layout-rows.png)

## Custom

The moment you arrange panes by hand, the tab switches to Custom and Remux stops rearranging it. Any of these does it:

- splitting a pane (`Ctrl-a p v`, `Ctrl-a p s`)
- resizing (`Ctrl-a p R` then `h`/`j`/`k`/`l`, or dragging the border between two panes)
- moving a pane (`Alt-H`/`J`/`K`/`L`)
- stacking or unstacking a pane

`Ctrl-a p n` is the exception: it opens a pane *placed by the current layout*, so an automatic tab stays automatic.

![Custom layout](../../assets/screenshots/layout-custom.png)

`Ctrl-a p R` is a sticky group: after the first resize the which-key menu stays open, so you can keep pressing `h`/`j`/`k`/`l` to resize by 5 cells at a time. Press `Esc` when you're done.

You can also drag the border between two panes with the left mouse button. The border follows the pointer, and the two panes on either side of it are resized. In the tmux style the border is the divider line; in the zellij style it is either of the two frame lines that face each other. Where two borders meet, the longer, outer one is dragged. A click on a border does nothing: it does not focus a pane or switch the tab to Custom. The drag belongs to Remux even over an application that tracks the mouse, because the application cannot see the border. No drag starts while the tab is zoomed, in Monocle, under the popup terminal or a float zoom, or in Visual mode, where a drag selects text.

## Choose the default and the cycle

`default_layout` sets the layout every new tab starts in: a new session's first tab, `Ctrl-a t n`, `remux new-tab`, and a pane moved to a new tab.

```toml
[appearance]
default_layout = "grid"   # bsp (default) | master | master_left | master_right | monocle | grid | columns | rows | custom
```

The `[layouts]` section turns automatic layouts on and off. Every layout is enabled by default; setting one to `false` drops it from the cycle for tabs and Views alike, and from the layout switcher, without changing the order of the rest.

```toml
[layouts]
master = false
monocle = false
```

- A new tab or View whose layout is disabled starts in the first enabled layout instead, and a warning goes to the log.
- Disabling every layout is treated as enabling all of them.
- A tab that is already in a layout you disable keeps it until you next cycle.
- The keys are the names on the status bar, so write `master_left` with an underscore. A key Remux does not know is ignored.
- Custom isn't listed. It's always reachable by splitting.

:::caution
`[layouts]` and `default_layout` are read by the **server** when it starts. Run `remux restart` after changing them.
:::

## Move panes

| Action | Keys |
|---|---|
| Move the pane left / down / up / right | `Alt-H` / `Alt-J` / `Alt-K` / `Alt-L` |
| The same, from the leader | `Ctrl-a p H` / `J` / `K` / `L` |

A move swaps the focused pane with its neighbour in that direction; focus travels with the pane. If there is no neighbour, because the pane is already at that edge, the pane is lifted out and placed against that edge, taking half the tab along its full length while everything else shares the other half.

## Zoom

| Action | Keys |
|---|---|
| Toggle zoom on the focused pane | `Alt-z`, `Ctrl-a z` or `Ctrl-a p z` |
| Toggle a fullscreen zoom, whatever the mode | `PaneToggleZoomFullscreen` (no default key) |
| Toggle a float zoom, whatever the mode | `PaneToggleZoomFloat` (no default key) |

A zoomed pane fills the tab while the rest of the layout waits behind it, untouched. The status bar shows a `Z` while a pane is zoomed.

![A zoomed pane with the Z flag on the status bar](../../assets/screenshots/pane-zoom.png)

Opening a new pane, cycling the layout or promoting a master releases the zoom. In Monocle there is nothing to zoom: the focused pane already fills the tab.

### Float zoom

With `mode = "float"` in the `[zoom]` section, `PaneToggleZoom` draws the pane in a framed box centred over the tab instead of filling it. `PaneToggleZoomFloat` does the same whatever the mode is. The layout underneath does not change: the other panes keep their place and size, and the floated pane's slot shows an empty, unfocused frame. The pane's terminal is resized to the box, and goes back to its slot's size when the float ends. Keyboard focus stays on the floated pane.

```toml
[zoom]
mode = "float"   # "fullscreen" (default) or "float"
width = 90       # percent of the area the tab's layout fills, 20-100
height = 90
```

A float ends when you:

- click outside the box. The click then acts as if the float had not been there.
- press `Alt-h` / `Alt-j` / `Alt-k` / `Alt-l`. The float snaps back and focus steps from the pane that was floated.
- split, cycle the layout, promote a master or close the pane, as for a fullscreen zoom.
- toggle either zoom action again.

The float and the [popup terminal](/remux/keybindings/) are never open together: opening one closes the other. The box covers the area the tab's layout fills, so it does not cover a sidebar. A click anywhere outside the box ends the float, a sidebar included. A float zoom works in Monocle, where a fullscreen zoom has nothing to do. A [view](/remux/views/) zooms its focused cell the same way, by the same commands and the local server's `[zoom]`. `[zoom]` is read by the **server** when it starts. Run `remux restart` after changing it.

## Pane stacks

A stack is several panes sharing one slot in the layout. Only one is visible at a time. Each of the others has a one-line title row: the panes before the shown one sit above its box and the panes after it below, and a click anywhere on a row expands that pane. The wheel on a row scrolls the shown pane, and a right click opens the row's pane menu.

![A pane stack drawn as title rows](../../assets/screenshots/stack-rows.png)

Every pane of a stack keeps the same size whichever one is shown, so moving through a stack resizes nothing; adding or removing a member changes the height by one row. Where a row's line is also the border of a split, a press off its title drags the split, as on any border.

`stack_style` under `[appearance]` picks the look:

| Value | Look |
|---|---|
| `"rows"` (default) | One title row for each hidden pane, as above |
| `"tabs"` | One strip on the box's top border naming every pane; click a name to switch |

Rows need `zellij_style` borders and room for a box of five lines. A stack too short for that, tmux-style borders and the [Monocle](#monocle) layout always use the strip. A fullscreen zoom shows the pane alone. `stack_style` is read by the server, so run `remux restart` after changing it; on a remote, the remote's own config decides.

![A pane stack with plain tab labels](../../assets/screenshots/stack-plain.png)

| Action | Keys |
|---|---|
| Open a new pane in the focused pane's stack | `Ctrl-a p a` |
| Next / previous pane in the stack | `Ctrl-a p ]` / `Ctrl-a p [` |
| Fold the focused pane into the neighbour's stack (left / down / up / right) | `Ctrl-a p S` then `h` / `j` / `k` / `l` |
| Take the focused pane out into its own slot (left / below / above / right of the stack) | `Ctrl-a p U` then `h` / `j` / `k` / `l` |

Unstacking only does something when the pane shares its stack with at least one other pane.

**Moving inside a stack.** The move keys understand stacks:

- `Alt-H` / `Alt-L` move the pane one place along its stack. At the end of the stack, the next press takes it out into its own slot on that side.
- `Alt-J` / `Alt-K` take it out of the stack at once, into a new slot below or above.

**Focus is stack-aware.** `Alt-h`/`j`/`k`/`l` step through the panes of a stack before crossing to the neighbouring slot.

With `stack_style = "tabs"`, the names can be drawn as chips. Set `tab_style` under `[appearance.theme]` (see [Theme](/remux/theme/)):

![A pane stack with rounded tab chips](../../assets/screenshots/stack-rounded.png)

## Move a pane to another tab

`Ctrl-a p t` opens a picker listing every session on the server the pane is on, each under its own heading with a `+ new tab` row and its tabs. The pane's own session comes first, without the tab the pane is in. Move with `j`/`k` (or the arrows), `g`/`G` to jump to either end, `Enter` to pick, and `Esc` or `q` to cancel. A list taller than the terminal scrolls to keep the highlighted row in view.

![Move pane to tab picker](../../assets/screenshots/move-to-tab.png)

The pane moves with its program and scrollback intact, and the target tab becomes the active one with the pane focused.

- Into an automatic tab, the pane joins its layout.
- Into a Custom tab, it splits that tab's focused pane side by side.
- `+ new tab` builds the tab in your `default_layout`, in the session it is listed under.
- Into another session, you follow the pane: your client switches to that session, and `Alt+o` takes you back.
- A tab left with no panes is closed. A session left with no tabs is closed too, and anyone else attached to it is moved to another session, as when its last pane exits.
- A `remux split` typed in a moved pane opens beside it, in the session it is in now (see [the CLI](/remux/cli/#how-split-and-new-tab-pick-their-target)).
- The picker lists one server's sessions. A pane is never moved to a connected remote.
- A move that can't work is refused and leaves everything as it was: for example, sending the only pane of the only tab to a new tab in its own session. That row is not offered; the picker closes without opening only when there is no other session either.

## Related

- [Views](/remux/views/): the same layouts, applied to panes from anywhere
- [Keyboard](/remux/keyboard/) and [Keybindings](/remux/keybindings/)
- [Config reference](/remux/config-reference/)
