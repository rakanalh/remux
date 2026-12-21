---
title: Sidebars
description: Dock sessions, agents, quota, views and files panels to the left, right or bottom edge.
---

A sidebar is a strip of panels docked to one edge of your terminal. It is drawn by the client, not the server: it is not a pane, it belongs to no session, and the panes simply get whatever space is left once every visible sidebar has taken its slice.

There are no sidebars by default. Declare one in `config.toml` to opt in.

![Sessions on the left, agents on the right and files along the bottom](../../assets/screenshots/sidebars.png)

## Add a sidebar

Each `[[sidebar]]` table docks one sidebar to an edge, and each `[[sidebar.panel]]` under it stacks one plugin inside it, in the order written. A good starting point is the session tree above the file browser:

```toml
[[sidebar]]
edge = "left"
size = 30
visible = true

  [[sidebar.panel]]
  plugin = "sessions"
  weight = 1

  [[sidebar.panel]]
  plugin = "files"
  weight = 1
```

Add an `agents` panel on another edge to watch your AI agents:

```toml
[[sidebar]]
edge = "right"
size = 34

  [[sidebar.panel]]
  plugin = "agents"
```

Sidebar changes apply as soon as you save the config. No restart is needed.

:::note
Reloading the config rebuilds the panels, so a `sessions` tree loses its expansion and selection on any config edit.
:::

## Sidebar fields

| Field | Required | Default | Meaning |
|---|---|---|---|
| `edge` | yes | — | `"left"`, `"right"` or `"bottom"`. There is no `"top"`. An unknown edge is a config error. |
| `size` | yes | — | Thickness: columns for `left`/`right`, rows for `bottom`. This is the starting size; you can resize at runtime. |
| `visible` | no | `true` | Whether the sidebar starts open. `false` starts it collapsed to a [strip](#collapse-to-a-strip). Once you toggle or resize a sidebar, its saved state wins at startup (see [What is remembered](#what-is-remembered)). |
| `style` | no | `"boxed"` | `"boxed"` frames the sidebar like the panes; `"flat"` draws one quiet divider column instead. Only the edge differs: see [Look](#look). An unknown value is a config error. |
| `collapse_to_strip` | no | `true` | Whether collapsing leaves a one-cell strip behind. `false` hides the sidebar completely. See [Collapse to a strip](#collapse-to-a-strip). |

**One sidebar per edge.** All three edges can be used at once, but a second `[[sidebar]]` on an edge that is already taken is dropped with a warning in the log. To show two things on one edge, give that sidebar two panels.

Sizes are clamped so the panes keep at least 20 columns and 5 rows. A sidebar that cannot fit even when shrunk is hidden until the terminal is large enough again. The left and right sidebars own the corners; a bottom sidebar spans only the columns between them.

## Panel fields

| Field | Default | Meaning |
|---|---|---|
| `plugin` | — (required) | Which plugin to show: `sessions`, `agents`, `views`, `files` or `placeholder`. |
| `weight` | `1` | This panel's share of the sidebar relative to its siblings. Weights of 2 and 1 split the sidebar two thirds and one third. |
| `editor` | unset | `files` only: the editor to open files with, overriding the server's `$EDITOR`. Ignored by every other plugin. |
| `icons` | `emoji` | `sessions` only: what a row shows after its marker, `emoji`, `nerd` or `none`. `nerd` needs a Nerd Font and suits a terminal that cannot draw colour emoji. An unknown value warns and uses the default. Ignored by every other plugin. |

An unknown plugin name is skipped with a warning rather than rejected, so a config written for a newer Remux still loads. A sidebar with no usable panels is dropped entirely. Both tables are also in the [config reference](/remux/config-reference/#sidebar).

## Plugins

### sessions

A live tree of every session, tab and pane on the local server and every connected [remote](/remux/remotes/). It refreshes by itself whenever the tree changes.

| Key | Action |
|---|---|
| `j` / `k` (or arrows) | Move |
| `g` / `G` | Jump to the top / bottom |
| `l` / `h` (or Right / Left) | Expand / collapse the node |
| `Space` | Toggle the node |
| `Enter` | Jump to the selected session, tab or pane |

`l` and `h` always expand and collapse rather than toggling, so holding one down cannot flap a node open and shut.

:::note
In the [session manager](/remux/sessions/) overlay, `Space` marks panes for a View. In this panel it only opens and closes nodes.
:::

![The sessions panel with a remote connected](../../assets/screenshots/sidebar-sessions.png)

### agents

Every pane running an AI coding agent, on every connected server. Each agent takes two lines in every sidebar style:

```
● main · editor
  claude · pi
```

The first line is the agent's name: `session · tab`, using the tab's name once the session tree has arrived (its index until then). A [`pane_title`](/remux/theme/#pane-titles) template, a name you gave the pane, or the pane's own window title replaces that. The second line, dim, is the command, followed by ` · host` for an agent on a remote. A filled `●` marks an agent that is working or needs your input, and a hollow `○` one that is idle; the colours are the same as everywhere else (red needs your input, yellow is working). The row of the pane you are in gets a full-width band across both lines.

`j`/`k`/`g`/`G` move and `Enter` jumps to that pane, wherever it is. See [Agents](/remux/agents/) for how detection works and how to configure it.

![The agents panel docked beside the panes](../../assets/screenshots/sidebar-agents.png)

### quota

How much of your Claude and Codex plan limits is used, on the machine you are looking at:

```
quota · local

Claude                     max
5h   ▆▆▆▆▆▆▆▆▆▆▆▆▆▆▆  31% 2h10m
week ▆▆▆▆▆▆▆▆▆▆▆▆▆▆▆  92%    3d

Codex                     free
30d  ▆▆▆▆▆▆▆▆▆▆▆▆▆▆▆   0%   21d
```

Each provider shows its plan and one line per limit: the limit's period, a bar, the percent **used**, and the time until it resets. The filled part of the bar is coloured and the rest is dim. It turns to the activity colour from 75% and to the alert colour from 90%. A narrow sidebar drops the reset time first, then the bar. 32 columns show everything.

The header names the machine. The panel follows you: switch to a tab on a remote, or focus a remote's cell in a [View](/remux/views/), and it shows that remote's limits. A remote that drops reads `not connected`.

| Key | Action |
|---|---|
| `j` / `k`, `g` / `G` | Scroll, when not everything fits |
| `r` | Fetch new numbers now (at most once every 10 seconds) |

There is nothing to configure. The server asks the `claude` and `codex` programs installed on its own machine, using the logins they already have: Remux never reads your credentials, and asking costs no tokens. It asks every five minutes, and only while a quota panel is on screen somewhere. The programs are looked up on the `PATH` of your login shell.

| The panel says | Meaning |
|---|---|
| `no agent CLI found` | Neither program is installed and set up on that machine. A provider that is missing is left out when the other one is there. |
| `no plan login` | The program has no subscription login, for example because it uses an API key. |
| `unavailable` | The program did not answer, or its answer could not be read. It is asked again later. |
| `12m old` and dim numbers | The last refresh failed; these are the previous numbers and their age. |
| `reset` | The limit has reset since the last refresh. |

The remote must run the same Remux version, as for everything else.

### views

Every [View](/remux/views/) on the local server, in the order they were created. Each view takes two lines:

```
* review
  2 cells · grid
```

The first line is the view's name. The view this client has on screen is marked with `*` and a full-width band across both lines; with no view on screen, nothing is marked. The second line, dim, is the number of cells and the layout, followed by ` · zoomed` while a cell is zoomed. The list follows views created, renamed or deleted from any client, and the mark follows you as you enter, switch and leave views.

`j`/`k`/`g`/`G` move and `Enter` enters the selected view. `Enter` on the view already on screen moves the keyboard to its cells. To create, rename or delete views, use the [session manager](/remux/sessions/).

### files

A built-in file browser with nothing to install or configure.

| Key | Action |
|---|---|
| `j` / `k` (or arrows) | Move |
| `g` / `G` | Jump to the top / bottom |
| `l` (or Right) | Enter the selected directory |
| `h` (or Left) | Go up a level, landing on the directory you left |
| `.` | Show or hide hidden entries |
| `r` | Re-list now |
| `Enter` on a file | Open it in a split running an editor |

`Enter` on a file opens a new split running an editor, and the keyboard moves to that split with it. `l` never opens a file; only `Enter` does.

Inside a [View](/remux/views/), opening a file leaves the view and opens the split in the session you entered the view from. If that session is gone, the split opens in the most recent other live session you held on that server. If there is none, the view stays and nothing opens.

The editor is resolved **on the server that holds the file**: the panel's `editor` if you set one, else that server's `$EDITOR`, else `vi`. That matters for remotes, where your local `$EDITOR` may not exist.

```toml
[[sidebar.panel]]
plugin = "files"
editor = "hx"
```

The panel re-lists itself about every two seconds while it is on screen, so files created or deleted elsewhere appear and disappear without a keystroke, and the cursor stays on the entry it was on. A hidden sidebar polls nothing. Very large directories are capped at 5000 entries, and the panel says so. A directory it cannot read shows the reason instead of an empty list.

![The files panel](../../assets/screenshots/sidebar-files.png)

#### Which directory it shows

The panel follows the **focused pane's** directory, and it updates when **focus moves**, not when you `cd`. Typing `cd ~/project` in a pane does not move the panel; move focus away and back, or navigate the panel yourself with `h`/`l`. While you are somewhere you chose, the panel stops following focus.

It also follows the pane's machine. Focus a pane on a remote and the panel lists that remote's filesystem.

### placeholder

A test fixture that paints its own name and size. It exists for checking sidebar geometry; there is no reason to use it day to day.

## Move in and out

`Alt-h`/`Alt-j`/`Alt-k`/`Alt-l` move focus into and out of a sidebar exactly as they move between panes. There is nothing new to learn: from the leftmost pane, `Alt-h` enters a left sidebar.

The `b` group under the prefix manages sidebars:

| Keys | Action |
|---|---|
| `Ctrl-a b h` | Collapse or expand the left sidebar |
| `Ctrl-a b l` | Collapse or expand the right sidebar |
| `Ctrl-a b j` | Collapse or expand the bottom sidebar |
| `Ctrl-a b b` | Cycle focus through every visible panel, then back to the panes |

Focusing a collapsed sidebar (`Alt-h`/`Alt-l`, or `Ctrl-a b b`) expands it.

With the mouse, click a row to select it, click the collapse button to collapse a sidebar, and click a collapsed strip to expand it (see [Collapse to a strip](#collapse-to-a-strip)).

A right click on a row of the `sessions`, `agents` or `files` panel selects it and opens a [context menu](/remux/keybindings/#context-menu) for that row: switch, rename or kill a session, switch, rename or close a tab, jump to, zoom or close an agent's pane, open a file in a split or copy a path. The `quota`, `views` and `placeholder` panels and rows that have no action, such as a server or a pane row of the sessions panel, open no menu.

:::tip
There are no default keys that jump straight into a sidebar, but the actions exist. Bind them under `[keybindings.command.b]` if you want them:

```toml
[keybindings.command.b]
H = "SidebarFocusLeft"
L = "SidebarFocusRight"
J = "SidebarFocusBottom"
```
:::

## Collapse to a strip

Every expanded sidebar carries a small button, a three-cell chip on the last row inside the sidebar, next to the divider or frame: ` ◀ ` on a left sidebar, ` ▶ ` on a right one and ` ▼ ` on the bottom one. Click it to collapse the sidebar.

A collapsed sidebar does not vanish. It shrinks to a one-cell strip along its edge (one column, or one row for the bottom sidebar), filled and carrying a centred chip that points back the other way: `▶`, `◀` or `▲`. Click anywhere on the strip to expand the sidebar again. The strip is only chrome: it holds no panel and never takes the keyboard, and the panes get the rest of the terminal.

The keyboard does the same. `Ctrl-a b h`/`l`/`j` collapse to the strip and expand from it, and focusing a collapsed sidebar expands it. Collapsing and expanding work the same inside a [View](/remux/views/).

Set `collapse_to_strip = false` on a sidebar to go back to hiding it completely: the button then removes the sidebar and only the keyboard brings it back. Like any sidebar, a strip is dropped on a terminal too small to keep the minimum pane area.

## Resize

While a panel has focus, the pane-resize keys (`Ctrl-a p R` then `h`/`j`/`k`/`l`) act on the sidebar instead:

- Across the edge (left/right for a side sidebar, up/down for the bottom one) resizes the **sidebar**.
- Along the edge adjusts the focused **panel's weight** against its siblings.

With the mouse, drag the sidebar's inner frame line (the side facing the panes) to resize the sidebar, or drag the rule between two stacked panels to change how they share it. The sidebar follows the pointer, and the panes are resized as you drag. A sidebar stops at the smallest size its panels can use, and a drag never pushes a panel out of the sidebar. The new size or split is saved when you let go; a click without a drag changes nothing. A collapsed strip, and a sidebar too small to carry a frame, have no line to drag. Dragging works inside a [View](/remux/views/) too, but not while a prompt, an overlay or a menu is open.

After a rule drag the panels' weights are saved as cell counts, and a resize key then moves the rule by the key's amount in cells (5 for the default `Ctrl-a p R` keys), growing or shrinking the focused panel against its neighbour. A sidebar whose rules were never dragged keeps the usual one-unit weight steps, and so does one whose terminal has been resized since its last rule drag.

## What is remembered

Each sidebar's collapsed or expanded state, its size, and each panel's weight are saved to `$XDG_STATE_HOME/remux/sidebar.json` (by default `~/.local/state/remux/sidebar.json`) and restored the next time you start. At startup the saved state wins: the `size` and `visible` in your config are only the defaults for a sidebar with no saved state yet. While Remux is running, a value you change in the config takes effect when you save; values you did not touch keep what you last set at runtime.

## Look

Every panel shares one look, whatever the plugin or style: a column of padding on the left, a lowercase bold header on a full-width bar followed by a blank row, and a full-width band behind the selected row. A rule separates stacked panels. The bar is dark (`sidebar_header_bg`) with a dim title; while its panel has the keyboard it becomes a solid blue bar (`sidebar_header_active_bg`) with a dark title (`sidebar_header_active_fg`).

`style` changes only the edge against the panes:

| `style` | Edge |
|---|---|
| `"boxed"` (default) | A frame in the same `border_style` as the panes: a rounded box under `zellij_style`, a single divider under `tmux_style`. |
| `"flat"` | No frame, just one quiet divider column (row, for the bottom sidebar) in `sidebar_divider_fg`. |

The frame or divider is drawn inside the sidebar's `size`. A boxed sidebar takes the active border colour under `zellij_style` while one of its panels has focus, and `Ctrl-a g` reframes boxed sidebars along with the panes. The colours are the `sidebar_*` roles in [Theme](/remux/theme/#colour-roles).

## Migrating from `browser`

Older configs may carry one of two stale lines from before the two file panels merged:

| Old | Now |
|---|---|
| `plugin = "browser"` | Still loads, with a warning. Rename it to `"files"`. |
| `command = "…"` | **Ignored**, with a warning. Delete it, or use `editor` if you meant to override the editor. |

## Related

- [Agents](/remux/agents/): configure what the `agents` panel detects.
- [Remotes](/remux/remotes/): browse and jump across machines.
- [Configuration](/remux/configuration/) and the [config reference](/remux/config-reference/).
