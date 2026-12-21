---
title: Config reference
description: Every config.toml section and option, with defaults.
---

Every option Remux reads from `config.toml`, section by section. Every option is optional. **Reloads** says whether an edit applies live (the client picks it up on save) or needs `remux restart` (the server reads it once at startup). See [Configuration](/remux/configuration/) for where the file lives.

## `[general]`

Server-side. Needs `remux restart`.

| Option | Type | Default | Meaning |
|---|---|---|---|
| `default_shell` | string | unset | Program new panes run. Unset uses `$SHELL`, else `/bin/sh`. |
| `scrollback_lines` | integer | `10000` | Scrollback lines kept per pane. |
| `save_sessions` | bool | `true` | Save session state to disk after every structural change and on shutdown. `false` writes nothing and ignores `automatic_restore`. |
| `automatic_restore` | bool | `true` | On startup, bring saved sessions back live. `false` loads them as dormant entries you can revive from the session manager. |
| `mouse_auto_yank` | bool | `true` | Copy a mouse selection to the clipboard on release and clear it. `false` keeps the selection on screen so you can adjust it in Visual mode. |
| `allow_app_clipboard` | bool | `true` | Let programs in a pane set your clipboard with OSC 52. Clipboard reads are never served, whatever this is set to. |
| `resume_agents` | bool | `true` | Let an AI agent in a pane report its session, and type the agent's resume command into the pane's restored shell, such as ` claude --resume=<id>`. `false` refuses reports, so nothing is stored or typed. Needs `remux restart`. See [Resuming agents after a restart](/remux/session-restore/). |
| `resume_agent_delay_ms` | integer | `100` | Milliseconds a restore waits between typing one pane's resume command and the next, across every restored session, so several agents do not all start at once. Needs `remux restart`. |
| `resume_agent_args` | table of string arrays | empty | Extra words for an agent's resume command, keyed by agent name, as a `[general.resume_agent_args]` table: `claude = ["--dangerously-skip-permissions"]` types ` claude --dangerously-skip-permissions --resume=<id>`. The words go before the session reference, so `--` or a flag left without its value swallows or demotes it, and the pane can end up holding an id it is not running. An entry with a word holding a backslash or a control character is dropped with a warning, and that agent resumes without its extra words. A key that names no agent is warned about and never used. Needs `remux restart`. See [Resuming agents after a restart](/remux/session-restore/). |

## `[appearance]`

| Option | Type | Default | Reloads | Meaning |
|---|---|---|---|---|
| `border_style` | `"zellij_style"` \| `"tmux_style"` | `"zellij_style"` | restart | Boxed panes with names in the border, or minimal tmux-style dividers. `Ctrl-a g` toggles it at runtime. |
| `stack_style` | `"rows"` \| `"tabs"` | `"rows"` | restart | How a stack shows its hidden panes: a one-line title row each, above and below the shown pane's box, or one strip of names on its top border. Rows need `zellij_style` borders and room for a five-line box; tmux borders, a shorter stack and Monocle use the strip. An unknown value warns and means `"rows"`. |
| `default_layout` | `"bsp"` \| `"master"` \| `"master_left"` \| `"master_right"` \| `"monocle"` \| `"grid"` \| `"columns"` \| `"rows"` \| `"custom"` | `"bsp"` | restart | Layout every new tab starts in. If `[layouts]` disables it, new tabs use the first enabled layout. |
| `which_key_position` | `"anchored"` \| `"centered"` \| `"full_width"` | `"anchored"` | live | Where the which-key popup is drawn. |
| `popup_position` | `"float"` \| `"left"` \| `"right"` \| `"top"` \| `"bottom"` | `"float"` | live | Where the popup terminal sits. `float` is a framed box centred on the whole window, drawn over every sidebar. `top` and `bottom` dock a drawer across the window's full width, over the sidebars; `left` and `right` dock one beside the sidebars. A drawer leaves its outer edge open. The status bar row is never covered. A key bound to `PopupToggle <position> [size]` opens the popup at that position, and size, instead (see [Popup keys](/remux/keybindings/#popup-keys)). |
| `popup_width_pct` | integer | `80` | live | Width of the popup terminal, as a percentage of the window's columns for `float`, or of the content area (the window minus the sidebars) for `left` and `right`. Ignored by `top` and `bottom`, which span the window. Clamped to 20–100. A `PopupToggle <position> <size>` key overrides it for the popups it opens. |
| `popup_height_pct` | integer | `80` | live | Height of the popup terminal, as a percentage of the window's rows minus the status bar row, for `float`, `top` and `bottom`. Ignored by `left` and `right`, which run the full content height. Clamped to 20–100. A `PopupToggle <position> <size>` key overrides it for the popups it opens. |
| `pane_title` | string | unset | live | Template pane names are drawn from. Placeholders: `{title}`, `{command}`, `{session}`, `{tab}`, `{cwd}`, `{host}`. Unset shows the pane's title if it has one, else its command. |
| `status_bar_position` | `"top"` \| `"bottom"` | `"bottom"` | — | **Has no effect.** The status bar is always drawn on the bottom row. |

The popup keys are client settings too. Saving the file moves and resizes an open popup at once, and a runtime resize with the pane-resize keys (`Ctrl-a p R h/j/k/l`) is dropped when any of the three keys changes. The resize keys adjust the popup on the axis its position uses and ignore the other one. A runtime resize belongs to the position it was made at: widening a right drawer leaves the float as it was. Two tabs whose popups are open at different positions share one popup terminal size, so switching between them resizes the popups (programs inside redraw, as on any terminal resize).

Each tab has its own popup. The first `Alt-p` in a tab starts a shell in the directory of that tab's focused pane, and a popup stays open while you work in other tabs. The popup's terminal is as large as the smallest popup any client attached to the session asks for, so a second, smaller client shrinks it for everyone.

`pane_title` is a client setting: your client sends it to every server it views, remotes included, and each one names panes with it. A name set with `PaneRename` always wins over the template.

## `[appearance.theme]`

Colours for the UI chrome. Each value accepts:

- a named colour: `black`, `red`, `green`, `yellow`, `blue`, `magenta`, `cyan`, `white`, `dark_grey`, `bright_red`, `bright_green`, `bright_yellow`, `bright_blue`, `bright_magenta`, `bright_cyan`, `bright_white`. Also accepted: `dark_gray`, `light_grey`/`light_gray` (same as `bright_white`) and `light_<colour>` for each `bright_<colour>`. Case does not matter.
- a hex colour: `"#89b4fa"` (6 digits only)
- a 256-colour index: `{ ansi = 237 }`
- an RGB triple: `{ rgb = [137, 180, 250] }`

:::caution
An unrecognised colour name, `"reset"` included, falls back to the terminal's default colour. Remux does not warn about it.
:::

Defaults are the Catppuccin Mocha palette. Colours for pane frames, tab chips and the status bar are drawn by the **server** and need `remux restart`. Everything else, and `tab_style`, reloads live. See [Theme](/remux/theme/) for what each role colours.

| Option | Default |
|---|---|
| `mode_normal_fg` / `mode_normal_bg` | `"#1e1e2e"` / `"#a6e3a1"` |
| `mode_command_fg` / `mode_command_bg` | `"#1e1e2e"` / `"#89b4fa"` |
| `mode_visual_fg` / `mode_visual_bg` | `"#1e1e2e"` / `"#cba6f7"` |
| `mode_search_fg` / `mode_search_bg` | `"#1e1e2e"` / `"#f9e2af"` |
| `mode_mirror_fg` / `mode_mirror_bg` | `"#1e1e2e"` / `"#f38ba8"` |
| `mode_unknown_fg` / `mode_unknown_bg` | `{ ansi = 15 }` / `{ ansi = 238 }` |
| `frame_fg` | `"#585b70"` |
| `frame_active_fg` | `"#89b4fa"` |
| `frame_bg` | unset (the terminal's background) |
| `status_bar_fg` / `status_bar_bg` | `"#a6adc8"` / `"#181825"` |
| `tab_active_fg` / `tab_active_bg` | `"#1e1e2e"` / `"#89b4fa"` |
| `tab_inactive_fg` / `tab_inactive_bg` | `"#9399b2"` / `{ ansi = 237 }` |
| `tab_style` | `"plain"` (one of `plain`, `rounded`, `slanted`, `square`) |
| `tab_bell_fg` / `tab_activity_fg` / `tab_silent_fg` | `{ ansi = 9 }` / `{ ansi = 11 }` / `{ ansi = 10 }` |
| `layout_indicator_fg` / `layout_indicator_bg` | `{ ansi = 0 }` / `{ ansi = 245 }` |
| `search_count_fg` / `search_count_bg` | `{ ansi = 0 }` / `{ ansi = 11 }` |
| `sidebar_current_bg` | `"#3e385e"` |
| `sidebar_divider_fg` / `sidebar_selection_bg` | `"#313244"` / `"#313244"` |
| `sidebar_dim_fg` / `sidebar_name_selected_fg` | `"#6c7086"` / `"#cdd6f4"` |
| `sidebar_header_bg` | `"#181825"` |
| `sidebar_header_active_bg` / `sidebar_header_active_fg` | `"#89b4fa"` / `"#1e1e2e"` |
| `sidebar_button_bg` / `sidebar_strip_bg` | `"#45475a"` / `"#313244"` |
| `whichkey_fg` / `whichkey_bg` / `whichkey_key_fg` | `"#cdd6f4"` / `"#181825"` / `"#a6e3a1"` |
| `separator_fg` | `"#6c7086"` |
| `pane_label_fg` / `pane_label_bg` | unset / unset (the border's colour, on the terminal's background) |
| `session_name_fg` | `"#94e2d5"` |
| `search_match_fg` / `search_match_bg` | `"#1e1e2e"` / `"#585b70"` |
| `search_current_fg` / `search_current_bg` | `"#1e1e2e"` / `"#fab387"` |

`rounded` and `slanted` tab styles draw Powerline glyphs and need a Nerd Font. `square` works in any font.

## `[zoom]`

How `PaneToggleZoom` zooms the focused pane. Server-side, needs `remux restart`. See [Float zoom](/remux/layouts/#float-zoom).

| Option | Type | Default |
|---|---|---|
| `mode` | `"fullscreen"` \| `"float"` | `"fullscreen"` |
| `width` | integer, percent | `90` |
| `height` | integer, percent | `90` |

`fullscreen` fills the tab with the pane. `float` draws it in a framed, centred box over a layout that keeps its shape. `width` and `height` size the float as a percentage of the area the tab's layout fills (the window minus sidebars and the status bar), clamped to 20 to 100 like the popup's. They have no effect in `fullscreen` mode. `PaneToggleZoomFloat` always float-zooms and `PaneToggleZoomFullscreen` always fills the tab, whatever `mode` is.

## `[mouse]`

Read by the client, and again when the config file changes, so it applies to every server the client views.

| Option | Type | Default |
|---|---|---|
| `menu_modifier` | `"alt"` \| `"ctrl"` \| `"none"` | `"alt"` |

Hold `menu_modifier` with a right click to open the [pane menu](/remux/keybindings/#context-menu) even when the pane's application tracks the mouse. A plain right click still goes to the application, and neither half of a modified click reaches it. `"none"` turns the override off. Any other value, `"shift"` included, logs a warning and uses `"alt"`: terminals keep Shift+click for their own selection. Some terminals keep Alt+click or Ctrl+right-click for themselves and never report them; choose the other modifier, or open the menu with `Prefix p Space`.

## `[layouts]`

Which automatic layouts `LayoutNext` (`Alt-Space`, `Ctrl-a Space`) cycles through, for tabs and Views. Server-side, needs `remux restart`. The cycle order is fixed: bsp, master, master_left, master_right, monocle, grid, columns, rows.

| Option | Type | Default |
|---|---|---|
| `bsp` | bool | `true` |
| `master` | bool | `true` |
| `master_left` | bool | `true` |
| `master_right` | bool | `true` |
| `monocle` | bool | `true` |
| `grid` | bool | `true` |
| `columns` | bool | `true` |
| `rows` | bool | `true` |

A missing key counts as enabled. Custom is always available, because you get it by splitting or resizing by hand. Disabling every layout counts as enabling all of them, and a warning goes to the log. See [Layouts](/remux/layouts/).

## `[modes.command]`

| Option | Type | Default | Meaning |
|---|---|---|---|
| `timeout_ms` | integer | `500` | **Has no effect.** The which-key popup opens as soon as you press the leader. |

## `[keybindings.command]`

The leader, the command-mode key tree and the Alt shortcuts. Reloads live. The full syntax is on [Keybindings](/remux/keybindings/).

| Key | Value | Meaning |
|---|---|---|
| `leader` | key notation | Key that enters Command mode. Default `"Ctrl-a"`. |
| `"<Mod>-<key>"` (e.g. `"Alt-h"`) | action chain, `"@<group>"`, or `""` | A shortcut that works in Normal mode without the leader. The key needs a modifier. |
| a single character (e.g. `v`) | action chain or `""` | A binding pressed right after the leader. |
| `Left`, `Right`, `Up`, `Down` | action chain or `""` | An arrow key, at the top level or in a group. |
| `"Shift-Left"` etc., inside a group | action chain or `""` | Shift with an arrow key. At the top level the same key is a Normal-mode shortcut instead. |
| `[keybindings.command.<char>]` | table | A group of bindings. `_label` sets the name the which-key popup shows. |

An empty string (`""`) removes a default binding.

`[keybindings.normal]` is a **deprecated** alias for `[keybindings.command]`. It still works but logs a warning, and `[keybindings.command]` wins where both set the same key.

## `[keybindings.session_manager]`

One- or two-character chords used inside the session manager, mapped to action names. Reloads live. The defaults and the list of actions are on [Keybindings](/remux/keybindings/#session-manager-chords).

## `[keybindings.visual]`

**Has no effect.** Visual mode keys are built in and cannot be rebound.

## `[remotes.<name>]`

A remote Remux server reached over SSH. `<name>` is the label shown in the session tree. Reloads live. See [Remotes over SSH](/remux/remotes/).

| Option | Type | Default | Meaning |
|---|---|---|---|
| `ssh` | string | none (required) | SSH destination, e.g. `"user@host"` or a `~/.ssh/config` host alias. |
| `remux_path` | string | `"remux"` | Path to the `remux` binary on the remote. |
| `port` | integer | unset | SSH port, passed as `-p`. |
| `identity` | string | unset | Identity file, passed as `-i`. |
| `extra_args` | array of strings | `[]` | Extra `ssh` arguments, placed before the destination. |
| `auto_connect` | bool | `false` | Connect when the client starts, instead of the first time you expand the remote. |

```toml
[remotes.pi]
ssh = "pi@raspberrypi.local"
remux_path = "/usr/local/bin/remux"
auto_connect = true
```

## `[[sidebar]]`

A sidebar docked to one edge of the terminal. There are none by default. Declare one table per edge. A second sidebar on an edge that is already taken is dropped with a warning. Reloads live. See [Sidebars](/remux/sidebars/).

| Option | Type | Default | Meaning |
|---|---|---|---|
| `edge` | `"left"` \| `"right"` \| `"bottom"` | none (required) | Edge to dock to. An unknown value is a parse error. |
| `size` | integer | none (required) | Starting thickness: columns for `left`/`right`, rows for `bottom`. The frame is drawn inside it. |
| `visible` | bool | `true` | Whether it starts open. `false` starts it collapsed to a strip (unless `collapse_to_strip` is `false`). |
| `style` | `"boxed"` \| `"flat"` | `"boxed"` | The edge against the panes: `"boxed"` frames the sidebar in the pane border style, `"flat"` draws one divider column (row, for `bottom`) in `sidebar_divider_fg`. The inside looks the same either way. An unknown value is a parse error. |
| `collapse_to_strip` | bool | `true` | Collapsing (the chip, or `Ctrl-a b h`/`l`/`j`) leaves a one-cell clickable strip along the edge. `false` hides the sidebar entirely. |

Once you collapse or resize a sidebar, its size, collapsed state and panel weights are saved to `$XDG_STATE_HOME/remux/sidebar.json` and take precedence over `size` and `visible` on later starts.

### `[[sidebar.panel]]`

Panels stack inside their sidebar in the order written.

| Option | Type | Default | Meaning |
|---|---|---|---|
| `plugin` | string | none (required) | `sessions`, `files`, `agents`, `quota`, `views` or `placeholder`. An unknown name is skipped with a warning. `browser` is accepted as an old name for `files`. |
| `weight` | integer | `1` | This panel's share of the sidebar relative to its siblings. |
| `editor` | string | unset | `files` only: the editor to open a file with. Unset uses the server's `$EDITOR`, then `vi`. |
| `icons` | string | `emoji` | `sessions` only: what a row shows after its marker, `emoji`, `nerd` or `none`. `nerd` needs a Nerd Font. An unknown value warns and uses the default. |
| `command` | string | unset | **Deprecated and ignored**, with a warning. Use `editor`. |

```toml
[[sidebar]]
edge = "left"
size = 30

  [[sidebar.panel]]
  plugin = "sessions"

  [[sidebar.panel]]
  plugin = "files"
```

## `[agents]`

What the `agents` sidebar panel counts as an AI agent, and how it tells a blocked one. Server-side, needs `remux restart`. See [Agents](/remux/agents/).

| Option | Type | Default | Meaning |
|---|---|---|---|
| `commands` | array of strings | `["claude", "codex", "aider", "gemini", "omp", "opencode"]` | Foreground commands that count as an agent. Name the agent itself, not a launcher such as `node`. |
| `working_ms` | integer | `500` | A pane that got output within this many milliseconds shows as working. |
| `scan_rows` | integer | `24` | How many lines up from the bottom of the live screen the patterns are matched against. |

### `[[agents.pattern]]`

A regex that, when it matches near the bottom of an agent's screen, marks the agent as needing input.

| Option | Type | Default | Meaning |
|---|---|---|---|
| `name` | string | none (required) | Label that shows up in the server log. |
| `command` | string | unset | Only apply to this agent. Unset applies to every agent. |
| `regex` | string | none (required) | A Rust regex. An invalid one is skipped with a warning. |

:::caution[Patterns replace, they don't merge]
If you declare any `[[agents.pattern]]`, it replaces the whole built-in set. Copy the defaults you want to keep.
:::

The built-in patterns:

| `name` | `command` | `regex` |
|---|---|---|
| `claude-proceed` | `claude` | `(?i)do you want to (proceed\|continue\|allow\|use this api key)` |
| `claude-select` | `claude` | `(?i)enter to select.*esc to cancel` |
| `codex-approve` | `codex` | `(?i)would you like to (run\|make\|grant\|send)` |
| `codex-decline` | `codex` | `(?i)no, and tell codex what to do differently` |
| `omp-allow` | `omp` | `(?i)allow tool:` |
| `opencode-permission` | `opencode` | `(?i)permission required` |
| `opencode-allow` | `opencode` | `(?i)allow once\s+allow always\s+reject` |

In TOML, double the backslashes inside a basic string (`"allow once\\s+allow always"`) or use a literal string (`'allow once\s+allow always'`).

## `[notifications]`

Desktop notifications for agents on every connected server. Client-side, applies on save. See [Agents](/remux/agents/#desktop-notifications).

| Option | Type | Default | Meaning |
|---|---|---|---|
| `enabled` | boolean | `true` | Send desktop notifications at all. |
| `needs_input` | boolean | `true` | Notify when an agent starts waiting on an approval, question or permission prompt. |
| `finished` | boolean | `true` | Notify when an agent stops working: 3 s of quiet after at least 3 s of work. |
| `exited` | boolean | `true` | Notify when an agent leaves its pane. |
| `command` | array of strings | unset | Run this instead of `osascript` (macOS) or `notify-send` (Linux). An argument that is exactly `{title}` or `{body}` is replaced by that text. No shell is used. |

## Related

- [Configuration](/remux/configuration/): file location and reload behaviour
- [Keybindings](/remux/keybindings/): the default keymap and every bindable command
- [Theme](/remux/theme/): what each colour role paints
