---
title: Keybindings
description: Rebind keys, chords and modes under [keybindings].
---

Remux has two kinds of binding, and both are configured in `[keybindings.command]`:

- **Leader bindings.** Press the leader (`Ctrl-a` by default) and then one key, or a short sequence of keys, from a tree. A which-key popup shows what each key does as you go.
- **Shortcuts.** A single key with a modifier, such as `Alt-h`, that works straight from Normal mode without the leader.

Your bindings are merged on top of the defaults, so you only write the keys you want to change. Edits apply as soon as you save the file, with no restart.

On this page, `Prefix` stands for the leader, `Ctrl-a` by default. For a task-by-task tour of the default keys, see [Keyboard](/remux/keyboard/).

## Modes

| Mode | How you get there | What keys do |
|---|---|---|
| Normal | The default. `Esc` from any other mode. | Shortcuts first. Then the leader enters Command mode. Every other key goes to the program in the pane. |
| Command | The leader | Each key moves through the leader tree. `Esc` or a key with no binding returns to Normal. |
| Visual | `Prefix v` | Scrollback navigation and selection. See [Visual mode](#visual-mode). |
| Search | `Prefix s s`, or `/` in Visual mode | Type a query, `Enter` to search, then `n`/`N` to step through matches. |
| Command palette | `Prefix :` | Type to filter every command, `Tab` to complete, `Enter` to run. |
| Session manager | `Prefix x m` | The session tree, with its own [chords](#session-manager-chords). |

![The command palette listing commands](../../assets/screenshots/command-pallet.png)

## The leader

```toml
[keybindings.command]
leader = "Ctrl-a"
```

The leader takes the same [key notation](#key-notation) as shortcuts. A value that does not parse falls back to `Ctrl-a`.

:::caution[Changing the leader]
Pressing the leader twice looks up the leader's own letter in the tree. With the default, `Ctrl-a Ctrl-a` runs the `a` binding, which sends a literal `Ctrl-a` to the pane. If you change the leader, that binding does not follow. With `leader = "Ctrl-b"`, pressing the leader twice opens the `b` (Sidebar) group, and `Prefix a` still sends `Ctrl-a`. Rebind them together:

```toml
[keybindings.command]
leader = "Ctrl-b"
b = "SendKey Ctrl-b; EnterNormal"  # Ctrl-b Ctrl-b sends Ctrl-b to the pane
a = ""                             # drop the old send-Ctrl-a binding

[keybindings.command.B]            # the Sidebar group, moved to B
_label = "Sidebar"
h = "SidebarToggleLeft"
l = "SidebarToggleRight"
j = "SidebarToggleBottom"
b = "SidebarCycle"
```

A plain binding on `b` replaces the whole default `b` group, which is why the sidebar keys move.
:::

## Leader bindings

Under `[keybindings.command]`, a **single-character key** is a binding pressed right after the leader, and a **sub-table** is a group:

```toml
[keybindings.command]
v = "EnterVisualMode"               # Prefix v

[keybindings.command.t]             # Prefix t …
_label = "Tab"                      # name shown in the which-key popup
n = "TabNew; EnterNormal"           # Prefix t n
c = "TabClose; EnterNormal"         # Prefix t c (added)
x = ""                              # Prefix t x (default removed)
```

- Keys in the tree are single characters, or an arrow key written `Left`, `Down`, `Up` or `Right`. Uppercase counts as a different key (`p H` is not `p h`). Use `" "` for the space bar.
- Inside a group, `"Shift-Left"` (and `Shift-Down`, `Shift-Up`, `Shift-Right`) binds Shift with that arrow. At the top level of `[keybindings.command]`, `"Shift-Left"` is a [shortcut](#shortcuts) that works in Normal mode, not a key after the leader.
- Only plain characters, arrows and Shift+arrows reach the tree. `Tab`, `Enter` and keys with Ctrl or Alt cannot be bound inside a group.
- Wherever `h`/`j`/`k`/`l` pick a direction in the default tree (focus, move, stack, unstack, resize and `Prefix t m`), the arrows do the same, and Shift+arrows do what `H`/`J`/`K`/`L` do. The which-key popup shows a key and its arrow on one row, as `h/←`. Rebind the letter and the arrow keeps its old action and gets a row of its own.
- Groups nest: `[keybindings.command.p.S]` is the `Prefix p S` group.
- A group you re-declare is merged with the default one. Only the keys you list change.
- The built-in Resize group (`Prefix p R`) is **sticky**: after a resize the popup stays open so you can press `h`/`j`/`k`/`l` or an arrow again. `Esc` or any unbound key closes it. Groups you define yourself are not sticky.
- In the which-key popup, a binding you added is labelled with its action string.

### Action chains

A value is one action or several separated by `;`. They run in order.

```toml
n = "TabNew; EnterNormal"       # new tab, back to Normal
N = "PaneNew"                   # new pane, stay in Command mode
R = "PaneNew; ResizeRight 10"   # new pane, widen it, stay in Command mode
```

- With `EnterNormal` in the chain, you are back in Normal mode afterwards. Without it, you stay in Command mode at the top of the tree, ready for another binding.
- An action that opens something (a prompt, the palette, a switcher, a picker) ends the chain there.
- Arguments are separated by spaces. Put an argument that contains spaces in double quotes.

### Unbinding

Set a key to an empty string to remove it. This works for tree keys and for shortcuts:

```toml
[keybindings.command]
"Alt-z" = ""      # remove the Alt-z shortcut

[keybindings.command.p]
s = ""            # remove Prefix p s
```

## Shortcuts

Shortcuts are the `"<Modifier>-<key>"` entries under `[keybindings.command]`. They are checked in Normal mode **before** the key reaches the pane, and before the leader.

```toml
[keybindings.command]
"Alt-h" = "PaneFocusLeft"
"Alt-x" = "PaneNew; PaneFocusRight"
"Alt-p" = "@p"        # open the Pane group, as if you had typed Prefix p
"Alt-z" = ""          # unbind
```

- The key needs a modifier. A plain key, or `Shift` with a character, is skipped and a warning goes to the log.
- The value is an action chain, `""` to unbind, or `@<path>` to open a group of the tree (`"@p"`, `"@pR"`). An `@` path that is not a group is reported as an error.
- A shortcut stays in Normal mode. It does not need `EnterNormal`.
- A shortcut on your leader key replaces the leader.
- A shortcut takes its key away from the program in the pane. The default `Alt-Left`, `Alt-Down`, `Alt-Up` and `Alt-Right` (focus) and `Alt-Shift-Left` … `Alt-Shift-Right` (move) take keys that some programs use: word jumps in fish and zsh, `<M-Up>` in Neovim. Unbind the ones you need in the pane; `Alt-h/j/k/l` still focus:

```toml
[keybindings.command]
"Alt-Left" = ""
"Alt-Right" = ""
```

<!-- os-keys: off -->

## Key notation

Used by `leader`, shortcut keys and `SendKey`.

| Form | Examples |
|---|---|
| A single character | `a`, `H`, `,`, `1` |
| Modifiers + a key | `Ctrl-a`, `Alt-h`, `Alt-Space`, `Shift-Tab`, `Alt-Shift-Left`, `Ctrl-Alt-x`, `Cmd-k` |
| A named key | `Enter`, `Esc`, `Tab`, `BackTab`, `Space`, `Backspace`, `Up`, `Down`, `Left`, `Right`, `F1`–`F12` |

- Modifiers are `Ctrl-`, `Alt-`, `Shift-` and `Cmd-` (or `Super-`, the same modifier). They stack in any order: `Alt-Shift-Left` and `Shift-Alt-Left` are the same key.
- A `Cmd-` key reaches Remux only from a terminal that sends it in the kitty keyboard protocol's `CSI u` form, `ESC [107;9u` for `Cmd-k`. See [Cmd+K / Cmd+L](/remux/install/#macos-make-cmdk--cmdl-reach-remux).
- For Alt with Shift on a character, write the uppercase character: `Alt-H` is `Alt+Shift+h`. On a named key such as an arrow, write `Shift-`: `Alt-Shift-Left`.
- Names are case-sensitive: `Ctrl-a`, not `ctrl-a` or `C-a`.
- On macOS, `Alt-` is the Option key, and the config still spells it `Alt-`. See [macOS setup](/remux/install/#macos-make-option-work-as-alt).

## SendKey

`SendKey <key>` writes a key to the focused pane. It is how `Prefix a` passes the leader through:

```toml
[keybindings.command]
a = "SendKey Ctrl-a; EnterNormal"
```

Only characters are sent. `Ctrl-<letter>` sends the control character; `Alt` and `Shift` are dropped, so `SendKey Alt-x` sends a plain `x`. Named keys such as `Enter` or `Esc` send nothing.

<!-- os-keys: on -->

## Default bindings

### Leader tree

`Prefix` is the leader, `Ctrl-a` by default.

| Keys | Action | Notes |
|---|---|---|
| `Prefix Space` | `LayoutNext` | Cycle the tab's layout |
| `Prefix L` | `LayoutQuickSwitch` | Open the layout switcher |
| `Prefix z` | `PaneToggleZoom` | Zoom the focused pane (fullscreen or float, per `[zoom] mode`) |
| `Prefix g` | `ToggleStyle` | Switch between zellij and tmux border styles |
| `Prefix v` | `EnterVisualMode` | |
| `Prefix :` | `CommandPaletteOpen` | |
| `Prefix a` | `SendKey Ctrl-a` | Send the leader to the pane |
| `Prefix r` | `Redraw` | Repaint the screen after the terminal cleared it |
| `Prefix m` | `MirrorToggle` | Mirror mode on / off; `Esc` also ends it |
| `Prefix }` / `Prefix {` | `TabNext` / `TabPrev` | |
| **Pane**: `Prefix p …` | | |
| `n` | `PaneNew` | |
| `x` | `PaneClose` | |
| `v` | `PaneSplitVertical` | New pane to the right |
| `s` | `PaneSplitHorizontal` | New pane below |
| `h` `j` `k` `l` | `PaneFocusLeft/Down/Up/Right` | The arrows too |
| `H` `J` `K` `L` | `PaneMoveLeft/Down/Up/Right` | Shift+arrows too |
| `z` | `PaneToggleZoom` | Same as `Prefix z` |
| `c` | `PaneClearScrollback` | Same as `Cmd-k` |
| `Space` | `PaneMenu` | The pane menu, from the keyboard |
| `o` | `PopupToggle` | Popup terminal |
| `m` | `SetMaster` | |
| `r` | `PaneRename` | Prompts for a name |
| `t` | `PaneMoveToTab` | Opens a tab picker |
| `a` | `PaneStackAdd` | |
| `]` / `[` | `PaneStackNext` / `PaneStackPrev` | |
| `S h/j/k/l` | `PaneStackIntoLeft/Down/Up/Right` | Join the neighbour's stack. The arrows too |
| `U h/j/k/l` | `PaneUnstackLeft/Down/Up/Right` | Leave the stack. The arrows too |
| `R h/j/k/l` | `ResizeLeft/Down/Up/Right 5` | Sticky: keep pressing. The arrows too |
| **Tab**: `Prefix t …` | | |
| `n` | `TabNew` | |
| `x` | `TabClose` | |
| `r` | `TabRename` | Prompts for a name |
| `]` / `[` | `TabNext` / `TabPrev` | |
| `m` | `TabMove` | Moves the tab to the first position |
| `1`–`9` | `TabGoto 0`–`TabGoto 8` | |
| **Session**: `Prefix x …` | | |
| `s` | `SessionQuickSwitch` | Session switcher |
| `a` | `AgentQuickSwitch` | Agent switcher |
| `o` | `SessionSwitchLast` | Previous session |
| `n` | `SessionNew` | Prompts for a name |
| `r` | `SessionRename` | Prompts for a name |
| `d` | `SessionDetach` | |
| `m` | `OpenSessionManager` | |
| `f` | `SessionMoveToFolder` | Opens a folder picker |
| **Search**: `Prefix s …` | | |
| `s` | `EnterSearchMode` | |
| `e` | `BufferEditInEditor` | Scrollback in your editor |
| **View**: `Prefix w …` | | |
| `n` | `ViewNew` | |
| `a` | `ViewAddPane` | |
| `r` | `ViewRename` | |
| `x` | `ViewRemovePane` | |
| `g` | `ViewGotoTab` | |
| `Space` | `ViewLayoutNext` | |
| `q` | `ViewClose` | |
| `d` | `ViewDelete` | |
| **Sidebar**: `Prefix b …` | | |
| `h` / `l` / `j` | `SidebarToggleLeft` / `Right` / `Bottom` | |
| `b` | `SidebarCycle` | |

The `SidebarFocus*` actions have no default key. `Alt-h/j/k/l` move into and out of a sidebar the same way they move between panes.

### Shortcuts

| Key | Action |
|---|---|
| `Alt-h` `Alt-j` `Alt-k` `Alt-l` | `PaneFocusLeft/Down/Up/Right` |
| `Alt-Left` `Alt-Down` `Alt-Up` `Alt-Right` | `PaneFocusLeft/Down/Up/Right` |
| `Alt-H` `Alt-J` `Alt-K` `Alt-L` | `PaneMoveLeft/Down/Up/Right` |
| `Alt-Shift-Left` `Alt-Shift-Down` `Alt-Shift-Up` `Alt-Shift-Right` | `PaneMoveLeft/Down/Up/Right` |
| `Alt-,` / `Alt-.` | `TabPrev` / `TabNext` |
| `Alt-1` … `Alt-9` | `TabGoto 0` … `TabGoto 8` |
| `Alt-t` | `TabNew` |
| `Alt-s` | `SessionQuickSwitch` |
| `Alt-a` | `AgentQuickSwitch` |
| `Alt-g` | `LayoutQuickSwitch` |
| `Alt-o` | `SessionSwitchLast` |
| `Alt-z` | `PaneToggleZoom` |
| `Alt-p` | `PopupToggle` |
| `Alt-m` | `SetMaster` |
| `Alt-i` | `MirrorToggle` |
| `Alt-Space` | `LayoutNext` |
| `Cmd-k` | `PaneClearScrollback` |
| `Cmd-l` | `PaneClear` |

### Popup keys

`PopupToggle` takes an optional position, so you can bind separate keys that open the popup in different places. Every popup key is a plain show/hide toggle: when the popup is hidden, the key opens it at the position it names (or at `popup_position` when it names none); when the popup is visible, any popup key closes it, whatever position it names. Each tab's popup keeps the position and size it was opened at until it is closed. A key can also give the popup a size, in percent: `PopupToggle float 80` is 80% of the window on both axes, `PopupToggle float 80x60` is 80% wide and 60% high, and a drawer takes one number for the axis it sizes, `PopupToggle right 40` (width) or `PopupToggle bottom 30` (height). A size always follows a position, a drawer given `WxH` is a config error, and numbers are clamped to 20–100 like `popup_width_pct`. A key with no size uses `popup_width_pct` / `popup_height_pct`. The pane-resize keys adjust the popup on top of its key's size, and only for popups opened by a key with that same position and size. A View shows no popup, so popup keys do nothing inside one. The leader chord `Prefix p o` stays a plain toggle. Besides the popup keys, a left click outside the box and `PaneFocusLeft`, `PaneFocusDown`, `PaneFocusUp` and `PaneFocusRight` close the popup too: the click then acts as if the popup had not been there (a click on a tab only switches tabs, and the tab left keeps its popup), and the focus key steps one pane from the pane focused before the popup opened (with no pane that way, the popup closes and focus stays, and the keyboard never moves into a sidebar). The layout commands (split, move, stack, zoom, resize, layout) stay refused while the popup is up. These bindings are an example, not defaults:

```toml
[keybindings.command]
"Alt-p"  = "PopupToggle"
"Alt--"  = "PopupToggle bottom"
"Alt-\\" = "PopupToggle right"
"Alt-f"  = "PopupToggle float 90x70"
"Alt-]"  = "PopupToggle right 40"
```

## Context menu

A right click opens a context menu at the pointer. Its rows depend on what you clicked:

| Where you click | Rows |
|---|---|
| A pane, or the label of a stacked pane | The zoom for `[zoom] mode` (`Fullscreen zoom` or `Float zoom`) first and the other mode second, `Split right`, `Split down`, `Move to tab…`, `Break into new tab`, `Copy mode`, `Clear`, `Rename`, `Close`. A zoomed pane shows `Unzoom` instead of the zoom rows. |
| A tab label in the status bar | `Rename`, `Close` (asks first), `Move left`, `Move right` |
| A row of the [sessions panel](/remux/sidebars/) | Session: `Switch`, `Rename`, `Kill session`. Tab: `Switch`, `Rename`, `Close tab`. |
| A row of the agents panel | `Go to pane`, `Zoom` (zooms that pane and never releases a zoom), `Close pane` |
| A row of the files panel | A file: `Open in split`, `Copy path`. A directory: `Copy path`. |
| A cell of a [view](/remux/views/) | The zoom rows a pane shows (or `Unzoom`), `Go to tab`, `Remove from view`, `Close pane` (asks first). See [Right click in a view](#right-click-in-a-view). |

<!-- os-keys: off -->

Every row runs an action that already exists, so the menu adds no behaviour of its own. Each row shows its current binding from your config: a modifier shortcut such as `Alt-z` when one runs the action, otherwise the leader and the key path, such as `Ctrl-a p x`. A row with no binding shows none.

<!-- os-keys: on -->

The menu opens at the pointer and is moved to stay on screen. It draws over everything, sidebars and the popup terminal included. Move the highlight with the mouse, `j`/`k` or the arrow keys, run a row with a left click or `Enter`, and close the menu with `Esc` or `q`. A left or right click outside the menu closes it, and the click then acts as if the menu had not been there. Only one menu is open at a time, and it does not close the popup terminal.

A row that cannot apply is dimmed and cannot be chosen: `Move left` on the first tab, `Move right` on the last, `Fullscreen zoom` in a Monocle layout, where every pane is already full-area, and `Break into new tab` for a pane alone in its tab. `Kill session` and `Close tab` in a sidebar, and `Close` on a tab label, ask for confirmation in the same menu, as `d` does in the session manager. A menu taller than the screen shows only the rows that fit.

The pane rows act on the pane the menu was opened on, even if focus has moved since. `Move to tab…` opens the same tab picker as `Prefix p t` for that pane, `Break into new tab` moves it to a new tab of its session (the picker's `+ new tab`), `Copy mode` enters Visual mode on it as `Prefix v` does, and `Clear` clears it as `PaneClear` does.

### Right click and applications

The server decides what a right click on a pane does:

- A pane whose application asked for mouse events (modes 1000, 1002 or 1003) gets the right button as button 2, in SGR or the legacy encoding, and no menu opens.
- Any other pane opens the menu.
- The border of a pane always opens the menu, even when the application tracks the mouse, because the application cannot see its border.
- Inside the popup terminal, a right click goes to the popup's application when it tracks the mouse and does nothing otherwise. While the popup or a float zoom is up, a right click on a pane outside it does nothing. A right click on a float-zoomed pane opens its menu, which offers `Unzoom`.
- With `[mouse] menu_modifier` held (Alt by default), a right click on a pane opens its menu even when the application tracks the mouse, and neither the press nor the release reaches the application. Inside the popup terminal it does nothing. A plain right click is unchanged. See [`[mouse]`](/remux/config-reference/#mouse).
- In Visual mode, while a key chord is pending, and while a prompt or the session manager is open, a right click does nothing.

`Prefix p Space` (`PaneMenu`) opens the focused pane's menu from the keyboard, at the pane's top-left corner. It works over an application that takes the right button and in terminals that keep Alt+click or Ctrl+right-click for themselves. It does nothing in Visual or Search mode or while the popup is up. In a [view](/remux/views/) it opens the focused cell's menu.

Opening the menu on a pane or a tab first moves focus to it. Every row names the pane, tab or session that was clicked, so a row acts on that target even if the layout changed while the menu was open, and does nothing when the target no longer exists. Escaping the menu leaves the focus where the click put it.

Only the right button press and release are forwarded to applications. A right-drag is not: motion with the right button held reaches neither the application nor the menu. The border rule needs `border_style = "zellij_style"`, where each pane draws its own border. With `border_style = "tmux_style"` a pane has no border of its own, and the gap between panes belongs to no pane, so a right click there opens nothing; the label of a stacked pane opens that pane's menu in both styles.

### Right click in a view

A cell of a [view](/remux/views/) is an alias of a pane that lives elsewhere, so its menu offers what makes sense for an alias:

| Row | Does |
|---|---|
| The zoom rows, or `Unzoom` | Focuses the cell, then zooms it in the view, as `Prefix z` does. `Fullscreen zoom` is dimmed in Monocle. |
| `Go to tab` | Leaves the view for the cell's own pane, in its session and tab, on its own machine (`Prefix w g` for the focused cell). |
| `Remove from view` | Takes the cell out of the view. The pane lives on. |
| `Close pane` | Asks first, resting on Cancel, then closes the real pane on its own machine and takes the cell out of the view. |

A right click on a cell's content goes to the pane's application when it tracks the mouse, and opens the menu otherwise; the pane's own server decides, so this works for a cell on a remote. A right click on a cell's border, on a cell with nothing live in it (not restored, closed, disconnected, or showing **Active in session**), or with `[mouse] menu_modifier` held always opens the menu, and the application gets nothing. `Prefix p Space` opens the focused cell's menu. A right click never moves the view's focus and does not end a float zoom; the Monocle title strip has no menu.

For a cell whose pane cannot be reached, `Go to tab` and `Close pane` are dimmed, and the view's bar says why, for example `session not restored: Go to tab and Close pane are unavailable`. A click on a dimmed row shows the reason again.

## Session manager chords

Inside the session manager (`Prefix x m`), one- or two-key chords act on the selected row. Rebind them under `[keybindings.session_manager]`:

```toml
[keybindings.session_manager]
tn = "TabNew"
tc = "TabClose"    # add a chord
tx = ""            # remove a default chord
```

| Chord | Action | Chord | Action |
|---|---|---|---|
| `tn` | `TabNew` | `sn` | `SessionNew` |
| `tx` | `TabClose` | `sx` | `SessionClose` |
| `tr` | `TabRename` | `sr` | `SessionRename` |
| `th` | `TabMoveLeft` | `sm` | `SessionMove` |
| `tl` | `TabMoveRight` | `fn` | `FolderNew` |
| `pn` | `PaneNew` | `fx` | `FolderDelete` |
| `px` | `PaneClose` | `fr` | `FolderRename` |
| `pr` | `PaneRename` | `va` | `AddToView` |
| `vr` | `ViewRename` | `vx` | `ViewRemoveCell` |
| `vd` | `ViewDelete` | `tm` | `TabMoveToSession` |

- A chord is one or two printable characters. An invalid chord or an unknown action is skipped with a warning.
- If a character starts any two-key chord, a one-key chord on that same character is dropped, because the two-key chord wins.
- These names are only valid here. They are a separate set from the commands below.

The overlay's fixed keys (`Enter`, arrows, `j`/`k`, `h`/`l`, `q`, and so on) are not configurable. Chords are checked first. See [Sessions & persistence](/remux/sessions/).

## Visual mode

Visual mode keys are built in and cannot be rebound. `[keybindings.visual]` is accepted in the config but has no effect. The keys are listed in [Keyboard](/remux/keyboard/#visual-mode).

## Commands

Every action you can bind or run from the command palette. The names are PascalCase and case-sensitive. A typo is reported in the client log when the config loads.

### Panes

| Command | Does |
|---|---|
| `PaneNew` | Open a new pane in the active tab |
| `PaneClose` | Close the focused pane |
| `PaneSplitVertical` | Split the focused pane. The new pane goes to the right. |
| `PaneSplitHorizontal` | Split the focused pane. The new pane goes below. |
| `PaneFocusLeft` / `Right` / `Up` / `Down` | Move focus |
| `PaneMoveLeft` / `Right` | Move the focused pane. In a stack: along it, then out of it. |
| `PaneMoveUp` / `Down` | Move the focused pane. In a stack: out of it, above or below. |
| `PaneStackAdd` | Add the focused pane to a stack |
| `PaneStackNext` / `PaneStackPrev` | Focus the next or previous pane in the stack |
| `PaneStackIntoLeft` / `Right` / `Up` / `Down` | Move the focused pane into that neighbour's stack |
| `PaneUnstackLeft` / `Right` / `Up` / `Down` | Take the focused pane out of its stack, on that side |
| `PaneToggleZoom` | Zoom or unzoom the focused pane, as `[zoom] mode` says (fullscreen by default, or a float over the layout). Releases a zoom of either kind |
| `PaneToggleZoomFullscreen` | Zoom the focused pane to fill the tab whatever `[zoom] mode` says, or release a zoom of either kind. Refused in Monocle. No default key |
| `PaneToggleZoomFloat` | Zoom the focused pane as a float whatever `[zoom] mode` says, or release a zoom of either kind. No default key |
| `PaneMenu` | Open the [pane menu](#context-menu) for the focused pane, anchored at its top-left corner; in a View, the focused cell's [menu](#right-click-in-a-view). `Prefix p Space` by default. Does nothing in Visual or Search mode or while the popup is up |
| `PaneClear` | Send `Ctrl-l` to the focused pane, so the shell clears the screen. The scrollback stays. Like a `Ctrl-l` typed in a plain terminal, it goes to whatever program is running there, which reads it as input. `Cmd-l` by default |
| `PaneClearScrollback` | Clear the focused pane and drop its scrollback. When the shell is at its prompt it is also sent `Ctrl-l`, so it redraws the prompt. A running command, such as ssh, is sent nothing, and the line the cursor is on stays, moved to the top, as a native terminal's Cmd+K leaves it. On the alternate screen (a full-screen program) only the scrollback is dropped and nothing is sent. Works on a View's focused cell, on any machine. `Cmd-k` and `Prefix p c` by default |
| `PaneRename` | Rename the focused pane (prompts) |
| `PaneMoveToTab` | Move the focused pane to another tab or a new one, in any session on this server (opens a picker) |
| `PopupToggle [float\|left\|right\|top\|bottom] [size]` | Show or hide the active tab's popup terminal. A hidden popup opens at the named position, or at `popup_position` with none, sized by `size` in percent (`80` or `80x60` for a float, one number for a drawer's axis) or by `popup_width_pct` / `popup_height_pct` with none; a visible one closes, whatever the key names |
| `ResizeLeft` / `Right` / `Up` / `Down` `[amount]` | Resize the focused pane by `amount` cells (default `1`) |
| `SetMaster` | Make the focused pane the master pane. Any layout but `master`, `master_left` and `master_right` switches to `master` |
| `MirrorToggle` | Mirror mode on or off: typed and pasted input in Normal mode reaches every pane of the tab, or every cell of the View on screen, including panes hidden by zoom or Monocle and panes added while it is on (`remux split` included); a paste in Visual mode, the palette or a prompt goes to the focused pane only. The bar reads `[MIRROR N]`, N being the panes reached. `Esc` ends it too, and so does a switch of tab, View or session, or opening the popup. See [Mirror mode](/remux/keyboard/#mirror-mode) |

### Tabs

| Command | Does |
|---|---|
| `TabNew` | Create a tab |
| `TabClose` | Close the active tab |
| `TabNext` / `TabPrev` | Switch to the next or previous tab |
| `TabGoto <index>` | Switch to a tab by 0-based index. The index is required. |
| `TabMove [position]` | Move the active tab to a 1-based position. `0` or no argument moves it first. |
| `TabRename` | Rename the active tab (prompts) |

### Layouts

| Command | Does |
|---|---|
| `LayoutNext` | Cycle to the next enabled automatic layout |
| `LayoutSet <layout>` | Switch to a layout by name (`bsp` … `rows`, `custom`). Refused when `[layouts]` disables it |
| `LayoutQuickSwitch` | Open the layout switcher: the layouts `LayoutNext` visits, current one marked; `Enter` or `l` applies one. In a view, the view's layout |
| `ToggleStyle` | Switch between zellij and tmux border styles |

### Sessions and folders

| Command | Does |
|---|---|
| `SessionNew` | Create a session (prompts for a name) |
| `SessionRename` | Rename the current session (prompts) |
| `SessionDetach` | Detach this client. The session keeps running. |
| `SessionQuickSwitch` | Open the session switcher |
| `SessionSwitchLast` | Jump back to the previous session |
| `AgentQuickSwitch` | Open the agent switcher: every pane running an AI agent |
| `OpenSessionManager` | Open the session manager |
| `SessionMoveToFolder` | Move the current session to a folder (opens a picker) |
| `SessionSave` | Save session state to disk now (when `save_sessions` is on) |
| `SessionList` | Ask the server for the session list |
| `FolderNew <name>` | Create a folder |
| `FolderDelete <name>` | Delete a folder |
| `FolderMoveSession <session> [folder]` | Move a session into a folder, or out of one if you leave `folder` off |
| `FolderList` | Accepted, but does nothing |

### Views

| Command | Does |
|---|---|
| `ViewNew` | Create a view (prompts for a name) |
| `ViewAddPane` | Add a pane to the active view |
| `ViewRename` | Rename the active view |
| `ViewRemovePane` | Drop the focused cell from the view. The pane itself is untouched. |
| `ViewGotoTab` | Leave the view for the focused cell's pane, in its own session and tab on its own machine. A popup up on that tab is hidden, not closed. |
| `ViewLayoutNext` | Cycle the view's layout |
| `ViewClose` | Leave the view. It keeps existing. |
| `ViewDelete` | Delete the active view |

See [Views](/remux/views/).

### Sidebars

| Command | Does |
|---|---|
| `SidebarToggleLeft` / `Right` / `Bottom` | Collapse that sidebar to a strip, or expand it (hide or show it, with `collapse_to_strip = false`) |
| `SidebarFocusLeft` / `Right` / `Bottom` | Focus that sidebar, expanding it if it is collapsed or hidden |
| `SidebarCycle` | Move focus through every panel, then back to the panes |

See [Sidebars](/remux/sidebars/).

### Remotes

| Command | Does |
|---|---|
| `RemoteConnect <user@host\|alias>` | Open the session manager and connect to a remote, by SSH destination or by a `[remotes.<name>]` name |
| `RemoteDisconnect <alias\|dest>` | Disconnect a remote. Its sessions leave the switcher and tree. Nothing on the remote is stopped. |

See [Remotes over SSH](/remux/remotes/).

### Modes and input

| Command | Does |
|---|---|
| `EnterNormal` | Return to Normal mode |
| `EnterCommandMode` | Enter Command mode |
| `EnterVisualMode` | Enter Visual mode |
| `EnterSearchMode` | Search the scrollback |
| `BufferEditInEditor` | Open the scrollback in your editor |
| `CommandPaletteOpen` | Open the command palette |
| `SendKey <key>` | Send a key to the focused pane (not listed in the palette) |

:::note[Commands that prompt]
`TabRename`, `PaneRename`, `SessionRename` and `SessionNew` always open a name prompt, from a binding or from the palette. An argument written after them, such as `SessionNew "my project"`, is ignored.
:::

## Related

- [Keyboard](/remux/keyboard/): a tour of the default keys
- [Configuration](/remux/configuration/): where the file lives and what reloads live
- [Config reference](/remux/config-reference/): every other option
