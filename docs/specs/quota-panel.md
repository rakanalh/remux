# Spec: the `quota` sidebar panel

## Objective

A sidebar panel that shows how much of each coding agent's plan limits is used (Claude's 5-hour and weekly limits, Codex's windows) as progress bars, for **the machine the user is looking at**. Two machines can be signed in to different accounts, so the panel follows the focused tab, or the focused cell in a View, and names its machine.

## Success criteria

1. With `plugin = "quota"` configured, a signed-in Claude shows one bar per limit, with the percent used and the time to reset. Codex does the same.
2. Going from a local tab to a tab on remote `mini` changes the header to `quota · mini` and shows `mini`'s numbers. Moving View focus between a local cell and a `mini` cell does the same.
3. One machine's numbers are never shown under another machine's name, not even for one frame.
4. Nothing is spawned on a machine unless a client has the panel on screen and is looking at that machine.
5. Remux never opens a credential file, never calls a vendor API itself, and never logs or sends an account id.
6. A hung, missing, signed-out or changed CLI gives a short status in the panel. It never stalls the server, and no process of the CLI's own process group outlives the run. A process that starts a session of its own, such as an `ssh-agent` from an rc file, is not tracked.

## Assumptions (made without asking)

- Providers: Claude and Codex. No others, see Out of scope.
- Percentages mean **used**, as both vendors report them.
- A provider that is not installed, or was never set up, is left out instead of shown as an error.
- No new config section and no new theme keys.

## Where the numbers come from

The server on each machine runs that machine's own CLI. Observed on 2026-12-19 with Claude Code 2.1.353 and codex-cli 0.157.1.

| | Claude | Codex |
|---|---|---|
| Command | `claude -p --input-format stream-json --output-format stream-json --verbose --strict-mcp-config --setting-sources "" --no-session-persistence` | `codex app-server` |
| Request | control requests `initialize` (id `1`), `get_usage` with `skip_behaviors: true` (id `2`) | `initialize`, `initialized`, `account/rateLimits/read` (id 2) |
| Limits | `rate_limits.limits[]`, else `five_hour` / `seven_day` | `rateLimits.primary`, `rateLimits.secondary` |
| Plan | `subscription_type` | `planType` |
| Signed out | success, with `rate_limits_available: false`, `subscription_type: null` | error, `... authentication required to read rate limits` |

Neither call makes a model request. Claude's flags keep user hooks, plugins and MCP servers from starting and leave no session file. `skip_behaviors` is the CLI's own option for a usage meter: without it the CLI reads every transcript of the last seven days to build an analysis the panel does not show. Claude's request is **undocumented**, so every field is optional to the parser, and a reply it cannot read is `Failed`, never a made-up number.

Both CLIs create their config directory when it is missing. A provider is therefore run only if its config directory already exists (`$CLAUDE_CONFIG_DIR` or `~/.claude`, `$CODEX_HOME` or `~/.codex`). The check is existence only.

### Reply fields the parsers rely on

Claude, the line with `type: "control_response"` and `response.request_id: "2"`. Under `response.response`:

- `rate_limits_available`, `subscription_type`
- `rate_limits.limits[]`: `kind`, `group`, `percent` (or `utilization`), `resets_at` (ISO 8601 text), `scope`
- without a readable entry there: `rate_limits.five_hour` and `rate_limits.seven_day`, with `utilization` and `resets_at`

Codex, the line with `id: 2` and no `method`:

- `result.rateLimits.planType`
- `result.rateLimits.primary` and `.secondary`: `usedPercent`, `windowDurationMins`, `resetsAt` (Unix seconds)
- `error.message`

**Unconfirmed**, because no such reply was seen:

- a Claude weekly limit for one model: its `kind`, and where `scope` holds the name (tried: `scope` itself, `display_name`, `name`, `model.display_name`, `model`)
- a Codex `secondary` that is not null: read as having the shape of `primary`
- what either CLI answers for an API-key login

### Labels

- Claude: `session` is `5h`, `weekly_all` is `week`. Any other weekly limit is `week <scope name>` when a name can be read, else `week (other)`, so that it never looks like the overall weekly limit. An unknown kind shows the kind itself.
- Codex: from `windowDurationMins`, never from the position. `10080` is `week`, whole days are `Nd`, whole hours are `Nh`, else `Nm`; a window with no length is `limit`. A free plan has one `30d` window.
- Labels and plan names come from outside: control characters and invisible format characters (bidirectional controls, zero-width characters, variation selectors) are removed and the length is capped at 24 characters. A provider keeps at most 16 windows. The client applies the same rules again when a report arrives, and keeps at most 8 providers, because a remote may run a build that does not.

## Finding and running the CLI

A daemon started over ssh, or from a macOS GUI, has a thin `PATH`, and an nvm-installed `codex` is a `node` script, so both programs must be found. The rule is **what a new pane's shell would see**:

1. Run `<shell> -l -i -c` once, where the shell is the one a new pane runs (`[general] default_shell`, else `$SHELL`), printing its environment between two markers. Take only `PATH`, `CLAUDE_CONFIG_DIR` and `CODEX_HOME`. Never log the output.
2. It runs with no terminal, stdin on `/dev/null`, a 5 s limit, and `REMUX=1` with placeholder `REMUX_SESSION`/`REMUX_PANE`, so an rc file that starts remux only outside remux does not start it here.
3. If it gives no answer in time, use its last answer, or the server's own environment while there is none, for this round and ask again in the next one. An answer is cached for the server's life. A manual refresh asks again.

Each CLI run:

- its own session (`setsid`), cwd `/`, stderr discarded, `REMUX_*` and the variables that mark a running agent (`CLAUDECODE`, `CLAUDE_CODE_ENTRYPOINT`, `CLAUDE_CODE_SESSION_ID`, `CLAUDE_CODE_SSE_PORT`, `CODEX_THREAD_ID`, ...) removed;
- at most 20 s and 2 MiB of output;
- then: close stdin, wait up to 1 s for end of output, `SIGKILL` the process group, and only then reap the leader. An unreaped leader keeps its pid, so the group id cannot name somebody else's processes. The group matters because `codex` is a wrapper with a native child.
- No server lock is held while a CLI runs.

## Server behaviour

- One task owns fetching, on its own `Notify`. It is idle with no subscribers.
- The result is cached per server and shared by all clients. Each provider is fetched independently, at most one run at a time, and pushed as soon as it is ready.
- Refresh every 5 min while somebody is subscribed. After a failure the delay doubles, up to 30 min. Signed-out is an answer, not a failure, and so is a program that is not installed: both are checked again every 5 min.
- The schedule and the countdowns use a monotonic clock. It stops while the machine sleeps, so after a resume they lag until the next report.
- Subscribing sends the cached report at once and fetches only what is due, so moving between machines does not fetch each time.
- `RefreshQuota` fetches now, unless a provider was tried in the last 10 s.
- A failed refresh keeps the last good windows and marks the provider failed. A signed-out answer clears them.
- Log: provider, outcome category, duration, program path. On a change of outcome only. Never the reply.

## Wire (protocol 32 -> 33)

```rust
// ClientMessage
SubscribeQuota,
UnsubscribeQuota,
RefreshQuota,

// ServerMessage, a push
QuotaReport { providers: Vec<ProviderQuota> }

pub struct ProviderQuota {
    pub name: String,              // "Claude"
    pub plan: Option<String>,
    pub state: QuotaState,
    pub windows: Vec<QuotaWindow>, // kept from the last good answer when Failed
    pub age_ms: Option<u64>,       // of `windows`
}
pub enum QuotaState { Loading, Ready, NotInstalled, SignedOut, Failed(QuotaError) }
pub enum QuotaError { Timeout, Exited, Unreadable }
pub struct QuotaWindow { pub label: String, pub used_percent: u8, pub resets_in_ms: Option<u64> }
```

Reset times are sent as **time remaining**, because the two machines' clocks can differ. The client adds them to its own monotonic clock on arrival. `used_percent` is clamped to 0-100 and reads 100 only when the limit is reached. An older server cannot decode `SubscribeQuota` and drops the connection, hence the bump.

## Client behaviour

- **Target machine**: the focused cell's `ConnId` in a View, else the foreground connection. Computed once per event-loop pass and sent to panels as `PluginEvent::QuotaTarget` when it changes, and again after a config reload.
- **Subscription**: only the target connection, and only while a quota panel is actually placed. Hiding the sidebar, or a terminal too small for the panel, unsubscribes.
- **Cache**: the last report per `ConnId`. Switching shows that machine's last report at once, or `loading…`. Losing a connection drops its entry, since the account may differ afterwards, and a report read after that is ignored.
- **Expired window**: once a window's reset time passes, its percent is no longer true. Show `reset` and an empty bar until the next report.
- **Repaint**: the countdown must move on an idle screen, so the panel asks for a tick from a stored anchor, once a minute or at the next expiry, and that tick repaints.

### States

| State | Shown |
|---|---|
| no report yet | `loading…` |
| every provider not installed | `no agent CLI found` |
| one provider not installed | that provider is left out |
| signed out or API key | provider name, `no plan login` |
| failed, nothing known | provider name, `unavailable` |
| failed, older numbers known | the bars, dimmed, and `12m old` in place of the plan |
| target not connected | `not connected` |

Claude's reply does not tell an API-key user from a signed-out one, so one text covers both.

### Drawing

```
 quota · mini

 Claude                  max
 5h    ▆▆▆▆▆▆▆▆▆▆  31% 2h10m
 week  ▆▆▆▆▆▆▆▆▆▆  92%   3d

 Codex                  free
 30d   ▆▆▆▆▆▆▆▆▆▆   0%   21d
```

- The percent is always printed, so colour is never the only signal. A non-zero percent fills at least one cell. Only 100% fills the bar.
- Both parts of the bar are drawn with `▆` (U+2586), which leaves the top of the cell empty so that bars on consecutive rows do not touch. The filled part takes the colour below; the empty part uses `sidebar_dim_fg`.
- Below 75% the fill uses `tab_silent_fg`, from 75% `tab_activity_fg`, from 90% `tab_bell_fg`. The agents panel already uses the last two for its states.
- As the panel narrows, first the reset time goes, then the bar. The label and percent stay, but a label longer than 8 characters is cut when that keeps the bar. Minimum size is 14 columns by 3 rows.
- Too many lines: the window scrolls with `j`/`k`/`g`/`G`, and the blank row under the header shows `↑ N more` / `↓ N more`, as in the agents panel. There is no selected row, because a row has no action.
- `r` refreshes. A click gives the panel the keyboard and does nothing else. There is no context menu.

## Config

```toml
[[sidebar]]
edge = "left"
size = 30
  [[sidebar.panel]]
  plugin = "quota"
```

Not placing the panel is the off switch.

## Project structure

```
src/server/quota/mod.rs     cache, schedule (pure), fetch task
src/server/quota/run.rs     shell environment, child lifetime, bounds
src/server/quota/claude.rs  request lines and reply parser
src/server/quota/codex.rs   request lines and reply parser
src/client/sidebar/quota.rs the panel
tests/frame/quota.py         server harness
tests/pty/sidebar_quota.py   client harness
```

A provider is one entry in a table: name, program, config-dir rule, arguments, request lines, parser.

## Commands

```
cargo build
cargo test
cargo fmt --all --check
cargo clippy --all-targets --all-features -- -D warnings
cargo +1.97.0 clippy --all-targets --all-features -- -D warnings
python3 tests/frame/quota.py
python3 tests/pty/sidebar_quota.py
```

## Code style

As the code around it. Parsers are pure functions over bytes, and time is passed in:

```rust
fn parse_reply(line: &str, now: SystemTime) -> Option<Result<Reading, QuotaError>>;
```

`None` means "not the answer, keep reading".

## Testing strategy

- **Unit**: parsers on recorded replies with ids removed, missing and wrong-typed fields; labels; the schedule; bar and column arithmetic at 14 to 60 columns; expiry; cache isolation by `ConnId`.
- **Frame** (`tests/frame/quota.py`): real server, stub CLIs, child lifetime, sharing, redaction.
- **PTY** (`tests/pty/sidebar_quota.py`): real client and a fake remote with different numbers, by tab and by View cell.
- The developer's real CLIs must never run. The stub directory is first on `PATH` and again in the throwaway HOME's `.profile`/`.zprofile`, because a login shell rebuilds `PATH`. The harness asserts that the logged program path is inside its run directory.

## Boundaries

- **Always**: bound, time-limit and reap every child; show a state rather than a guess; run the redaction cases after touching the parser.
- **Ask first**: adding a provider that needs a credential or a network call; new dependencies.
- **Never**: read credential files; log or send raw replies; hold a server lock across a fetch.

## Out of scope

- Other providers. OpenCode and omp are front ends to other accounts, and no local quota query is known for them.
- Codex's extra per-model buckets (`rateLimitsByLimitId`), credits and spend.
- Alerts, history, forecasts, and two machines in one panel.
- Choosing between several accounts on one machine.

## Open questions

None that block the work. One risk is accepted: a Claude Code release may change `get_usage`, and the panel then reads `unavailable` until the parser is updated.
