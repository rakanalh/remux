---
title: Views
description: Compose panes from any session or machine into one cross-machine grid.
---

A **View** is a screen made of panes that already exist somewhere else: in other tabs, other sessions, or on other machines. Each cell is a live alias of the real pane. You see its output as it happens and what you type goes to it, while the pane itself stays where it is. Use a View to watch a build on one machine, a log tail on another and an agent in a third session, all at once, without moving any of them.

![A view in Grid layout with cells from local sessions and a remote](../../assets/screenshots/view-grid.png)

## Create a view

**From the session manager.** This is the quickest way to gather panes from several places.

1. Open the session manager with `Ctrl-a x m`.
2. Move to a pane and press `Space` to mark it. Mark as many as you like, across sessions, tabs and connected [remotes](/remux/remotes/).
3. Press `v` then `a`. The view picker opens.
4. Pick an existing view, or **New view** to create one.

With nothing marked, `va` adds the highlighted pane, or every pane of the highlighted tab.

**From the pane you're in.** `Ctrl-a w a` adds the focused pane to a view through the same picker.

A new view created from the picker is named `View 1`, `View 2` and so on, and opens straight away. Adding to an existing view doesn't switch to it. To create an empty view with a name of your choosing, press `Ctrl-a w n`.

## Enter and leave

| Action | Keys |
|---|---|
| Open a view | `Alt-s` or `Ctrl-a x s` (views are listed first in the switcher) |
| Leave the view; it stays available | `Ctrl-a w q` |

Views also appear under their own **Views** group in the session manager, at the top of the `local` server, above its folders and sessions. The group and each view start collapsed in a new client: `l` on the group shows your views, and `l` on a view shows its cells. The client remembers what you open or close until it exits. `Enter` on a view opens it; `Enter` on one of its cells opens it with that cell focused. Searching reaches views and cells inside collapsed rows.

## Work inside a view

A view takes over the keyboard while it's on screen. The familiar pane keys act on its **cells**:

| Action | Keys |
|---|---|
| Move focus between cells | `Alt-h` / `Alt-j` / `Alt-k` / `Alt-l` |
| Cycle the view's layout | `Alt-Space`, `Ctrl-a Space` or `Ctrl-a w Space` |
| Pick the view's layout from a list | `Alt-g` or `Ctrl-a L` |
| Zoom the focused cell | `Alt-z`, `Ctrl-a z` or `Ctrl-a p z` |
| Move the focused cell | `Alt-H` / `Alt-J` / `Alt-K` / `Alt-L` |
| Resize the focused cell | `Ctrl-a p R` then `h` / `j` / `k` / `l` |
| Resize two cells with the mouse | drag the border between them |
| Fold the focused cell into the neighbour's stack | `Ctrl-a p S` then `h` / `j` / `k` / `l` |
| Take the focused cell out of its stack, on that side | `Ctrl-a p U` then `h` / `j` / `k` / `l` |
| Next / previous cell in the stack | `Ctrl-a p ]` / `Ctrl-a p [` |
| Make the focused cell the master | `Alt-m` or `Ctrl-a p m` |
| Remove the focused cell from the view | `Ctrl-a w x` or `Ctrl-a p x` |
| Open a cell's menu: zoom, go to tab, remove from view, close pane | Right click the cell, or `Ctrl-a p Space` for the focused cell |

Everything else you type goes to the pane behind the focused cell.

:::caution
Removing a cell never closes the pane. `Ctrl-a p x`, which closes a pane in a normal tab, only takes the cell out of the view here. Other tab and pane commands, such as splitting or opening a tab, do nothing while a view is on screen.
:::

A right click on a cell whose application tracks the mouse goes to that application, as it does in a tab; on a cell's border, or with Alt held, it opens the cell's menu instead. The menu's `Close pane` is the one row that closes the real pane, and it asks first. See [Right click in a view](/remux/keybindings/#right-click-in-a-view).

## Layouts in a view

A view uses the same layout engine as a tab (see [Layouts](/remux/layouts/)). It starts in **Grid**, or in the first enabled layout if `[layouts]` turns Grid off, and cycles through whichever automatic layouts are enabled. The layout switcher (`Alt-g`) lists the same layouts, with the current one marked, and applies the one you pick. Moving or resizing a cell switches the view to `custom` until you next cycle or pick a layout; `custom` is never offered in the list, because the view does not remember the arrangement once it leaves it.

You can also drag the border between two cells with the left mouse button, as in a tab: the border is the same divider line (tmux style) or the two facing frame lines (zellij style), and it can reach every border, including one between two groups of cells that the keyboard resize cannot. The border moves when your local server has applied the change, so every terminal showing the view follows. A click on a border does nothing. Like a keyboard resize, a drag switches the view to `custom`, and it stays `custom` even if you drag the border back to where it began. No drag starts while a cell is zoomed or in Monocle; with a float zoom up, the first press outside the box only ends the float, and the next one can drag.

In Monocle, a title strip along the top names every cell:

![A view in Monocle layout with its title strip](../../assets/screenshots/view-monocle.png)

## Stacks in a view

Several cells can share one slot, as panes do in a tab's [stack](/remux/layouts/#pane-stacks). One of them is visible, the slot's bar names them all, and the cells can come from different sessions and machines. The keys are the tab's: `Ctrl-a p S` and a direction folds the focused cell into the stack of the neighbour on that side, and `Ctrl-a p U` and a direction takes it out again. Stacking and unstacking switch the view to `custom` and end a zoom. Switching to another layout drops the stacks, because the view does not remember the arrangement.

- `Ctrl-a p ]` and `Ctrl-a p [` show the next or previous cell of the stack. `Alt-h`/`j`/`k`/`l` step through it before they cross to the next slot.
- `Alt-H` and `Alt-L` move the focused cell along its stack, and at the end take it out. `Alt-J` and `Alt-K` take it out at once, below or above.
- A click on a title shows that cell. A right click on a title opens that cell's menu.
- The focused cell is always the visible one, on every terminal showing the view. A hidden cell keeps running and does not affect its pane's size.

When there is nothing to do, such as no neighbour on that side, the view's bar says so. `Ctrl-a p a`, which opens a new pane in the stack of a tab, is refused with a message too: a view only shows panes that exist, so add one with `Ctrl-a w a`.

## A pane in two places

A pane can be on screen in its own session and in a view at the same time. While its own tab is showing in any attached terminal, the view's cell shows an **Active in session** placeholder instead of a copy, and the pane keeps its full size in its real tab. The cell comes back as soon as you leave that tab.

## Manage views

| Action | Keys |
|---|---|
| New view (prompts for a name) | `Ctrl-a w n` |
| Rename the current view | `Ctrl-a w r` |
| Delete the current view, for every terminal | `Ctrl-a w d` |

In the session manager, with a view or one of its cells highlighted:

| Action | Keys |
|---|---|
| Rename the view | `v` `r` |
| Remove the highlighted cell | `v` `x` |
| Delete the view | `v` `d`, or `d` then `y` to confirm |

## Shared and saved

Views live on your local Remux server, so every terminal attached to it sees the same views. Adding a cell, moving focus, changing the layout or zooming in one terminal shows up in all the others. Their cells can still point at panes on any connected remote.

Views are saved with your sessions and come back after `remux stop` or `remux restart`, stacks included. A cell whose pane no longer exists is dropped, and a view left with no cells is deleted. A cell on a remote shows `checking` and the remote's name until this terminal has heard from that remote, and one whose session has not been restored yet says `session not restored`.

## Related

- [Sessions & persistence](/remux/sessions/): the session manager and the switcher
- [Remotes over SSH](/remux/remotes/): bring panes from other machines into a view
- [Layouts](/remux/layouts/)
