---
title: Agents
description: See which panes run an AI agent and whether each one is working, idle or waiting for input.
---

Remux notices which panes are running an AI coding agent such as Claude Code or Codex, and tells you what each one is doing. It answers one question across every session and machine: which of my agents needs me right now?

It works out of the box for `claude`, `codex`, `aider`, `gemini`, `omp` and `opencode`. The `[agents]` config section is optional.

## Agent states

Each agent pane is in one of three states, checked in this order:

| State | Colour (default) | Meaning |
|---|---|---|
| Needs input | red | A configured pattern matches the bottom of the pane's screen: the agent is blocked on a prompt or question. |
| Working | yellow | Output reached the pane within the last `working_ms` milliseconds. |
| Idle | dim | Neither. |

"Needs input" wins over "working": a spinner running under an approval prompt is still blocked. It also never fades on silence, because the prompt is still on screen.

The colours are theme roles: needs input uses `tab_bell_fg`, working uses `tab_activity_fg` and idle uses `status_bar_fg`. See [Theme](/remux/theme/).

## See your agents

### Agent switcher

Press `Alt-a` (or `Ctrl-a x a`) to open a list of every agent pane on the local server and every connected [remote](/remux/remotes/), coloured by state. It needs no sidebar.

| Key | Action |
|---|---|
| `j` / `k` (or arrows) | Move |
| `g` / `G` | Jump to the top / bottom |
| `Enter` or `l` | Jump to that pane |
| `Esc` or `q` | Close |

![The agent switcher listing agents on the local server and a remote](../../assets/screenshots/agent-switcher.png)

### Agents panel

For an always-visible list, dock an `agents` panel in a [sidebar](/remux/sidebars/):

```toml
[[sidebar]]
edge = "right"
size = 34

  [[sidebar.panel]]
  plugin = "agents"
```

Each agent takes two lines: its name, then a dim line with the command (and ` · host` on a remote). A filled `●` marks an agent that is working or needs input, a hollow `○` one that is idle. `j`/`k`/`g`/`G` move and `Enter` jumps to the pane. The row for the pane you are currently in gets a full-width band in `sidebar_current_bg`, and the selected row one in `sidebar_selection_bg`. See [Sidebars](/remux/sidebars/#agents) for the row layout.

![The agents panel docked beside the panes](../../assets/screenshots/sidebar-agents.png)

In the switcher, agents are named by your [`pane_title`](/remux/theme/#pane-titles) template. With no template, an agent shows its window title, or `command session/tab` (for example `claude main/1`) when it has none. Agents on a remote are prefixed with the remote's name. The panel names an agent `session · tab` unless a template, a pane name or a window title applies, and shows the command on its second line.

## Desktop notifications

Remux shows a desktop notification when an agent:

| Event | When |
|---|---|
| needs input | it moves into the needs-input state |
| finished | it stops working after at least 3 seconds of work, and stays quiet for 3 more |
| exited | it leaves its pane (the agent quit or the pane closed), and is still gone 3 seconds later |

They are on by default, on **macOS** (through `osascript`) and **Linux** (through `notify-send`, from libnotify). The client sends them, for agents on the local server and on every connected [remote](/remux/remotes/), so they appear on the machine you are sitting at. Nothing is sent while no client is running.

A notification is skipped when the agent's pane is focused in any client attached to its server, and when it is the pane this client is showing you, including a View cell. Two clients on the same machine attached to the same server show one notification between them, not two.

:::note[Older servers]
The server is what reports which panes are focused in its clients. A server from before desktop notifications, such as a remote you have not upgraded, does not report it, so only this client's own knowledge of where you are can skip a notification for one of its agents. That covers a View cell, and the focused pane while a `sessions`, `agents` or `files` panel is configured. Without such a panel you may get notifications for the pane you are looking at, and a pane focused in another client is never skipped. Upgrade the remote to fix both.
:::

The title names the agent by a name you gave the pane, your `pane_title` template, its window title, or `command session/tab` (`command host:session/tab` for a remote agent), followed by the event, for example `claude main/0 needs input`. The body says where it is: `session · tab N`, with the remote's name in front for a remote agent.

Turn it off, pick events, or use another notifier in `[notifications]`. Changes apply when you save the file:

```toml
[notifications]
enabled = true
needs_input = true
finished = false
exited = true
# command = ["terminal-notifier", "-title", "{title}", "-message", "{body}"]
```

The notification text comes from the pane's title, which any program in the pane can set, so it is only ever passed to the notifier as a separate argument and never through a shell. In `command`, an argument that is exactly `{title}` or `{body}` is replaced by that text.

:::note[macOS permission]
Notifications from `osascript` are shown as coming from Script Editor. If none appear, allow notifications for Script Editor in System Settings > Notifications.
:::

## Configure detection

```toml
[agents]
commands = ["claude", "codex", "aider", "gemini", "omp", "opencode"]
working_ms = 500
scan_rows = 24
```

| Key | Default | Meaning |
|---|---|---|
| `commands` | `["claude", "codex", "aider", "gemini", "omp", "opencode"]` | The foreground commands that count as an agent. Panes running anything else are not listed. |
| `working_ms` | `500` | How recently output must have arrived for a pane to read as working. |
| `scan_rows` | `24` | How many lines up from the bottom of the pane's live screen the patterns are matched against. Wrapped lines are joined first. |

The same options, with the exact built-in regexes, are in the [config reference](/remux/config-reference/#agents).

List the agent itself, never its launcher. An agent installed through npm or bun often runs as a `node` or `bun` shim, or is started with `npx`/`bunx`; Remux looks through the launcher to the agent it started. Listing `node` would put every Node REPL on the machine in the list.

:::caution
`[agents]` is read by the **server** at startup. After editing it, run `remux restart`. Saving the file alone changes nothing.
:::

## Blocked-prompt patterns

Each `[[agents.pattern]]` is a regular expression matched line by line against the bottom of the pane's screen. A match means the agent is waiting for you.

```toml
[[agents.pattern]]
name = "claude-proceed"
command = "claude"
regex = "(?i)do you want to (proceed|continue|allow|use this api key)"
```

| Field | Meaning |
|---|---|
| `name` | A short label, written to the server log when this pattern decides a pane's state. |
| `command` | The agent this pattern applies to. Omit it to apply the pattern to every agent. |
| `regex` | The pattern, in Rust regex syntax. An invalid one is logged and skipped; the others still work. |

Remux ships these patterns:

| Name | Agent | Matches |
|---|---|---|
| `claude-proceed` | `claude` | Permission prompts ("Do you want to proceed?" and similar) |
| `claude-select` | `claude` | The question menu's footer ("Enter to select … Esc to cancel") |
| `codex-approve` | `codex` | Approval prompts ("Would you like to run …") |
| `codex-decline` | `codex` | The "No, and tell Codex what to do differently" option |
| `omp-allow` | `omp` | "Allow tool:" |
| `opencode-permission` | `opencode` | "Permission required" |
| `opencode-allow` | `opencode` | The "Allow once / Allow always / Reject" row |

:::caution
Declaring **any** `[[agents.pattern]]` replaces the whole shipped set; there is no merge. Copy the defaults you want to keep from `config.sample.toml` into your config alongside your own.
:::

:::tip
Match something that disappears once the prompt is answered, such as a hint line. A pattern that matches text left behind after you answer keeps the pane red indefinitely.
:::

The server log records why each pane was classified as it was, and which pattern matched. If a pane is stuck on "needs input" or never turns red, check `server.log` (see [Troubleshooting](/remux/troubleshooting/#logs)), adjust the pattern and run `remux restart`.

## Resume after a restart

A restart normally brings every pane back as a fresh shell. Install an agent's resume integration, such as `remux integrate claude-resume`, and a pane running that agent comes back with it reopened on the same conversation. It covers Claude Code, Codex, pi, omp and OpenCode; see [Resuming agents after a restart](/remux/session-restore/).

## Platform support

Detection reads the pane's foreground process, so it sees `claude` running inside your shell. It works on **Linux and macOS**. What matters is the platform of the **server** running the pane: a macOS client attached to a Linux server detects fine, and the reverse too.

A server that cannot detect agents shows `<server>: no detection` in the list (for example `local: no detection`) rather than an empty list that would look like "no agents running".

## Related

- [Resuming agents after a restart](/remux/session-restore/): reopen each agent's conversation after `remux restart`.
- [Sidebars](/remux/sidebars/): dock the agents panel, or the [quota panel](/remux/sidebars/#quota) that shows how much of your Claude and Codex plans is used.
- [Remotes](/remux/remotes/): see agents on other machines.
- [Configuration reference](/remux/config-reference/#notifications): `[notifications]`.
- [Theme](/remux/theme/): state colours and `pane_title`.
