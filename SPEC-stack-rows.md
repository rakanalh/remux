# Spec: stack-rows

Zellij-style rows for a pane stack in a normal tab. Based on `master` at 1ccf74b (protocol 33).
**Nothing here has been run.** Every finding was read off the code; line numbers are from that commit.

## Objective

In a tab, each collapsed member of a stack gets its own one-row title line. Members before the
active one sit above it, members after it sit below, and the active pane is the expanded box.

```
╭ api ──────────────────╮
╭ logs ─────────────────╮
│ content               │
╰───────────────────────╯
╰ tests ────────────────╯
```

- `[appearance] stack_style = "rows" | "tabs"`, default `"rows"`. `"tabs"` is today's look.
- Automatic Monocle keeps the tab strip under both values.
- tmux borders keep their one-row tab bar: rows need Zellij borders.
- A stack too short for rows falls back to the strip.

Out of scope: Views, which must render exactly as now; new keys; activity, exit or scroll markers
on a title row; Zellij's newer list look (finding 1).

## Findings the design rests on

### Zellij

Read in the source of v0.46.1 (released 2026-11-24) and of `main` at `ffc52e2e`, and in the options
page of the docs. Zellij was not run.

1. **The sketch is Zellij's classic look, no longer its default.** `stacked_pane_list` defaults to
   `true` and draws the titles as a list, with the expanded pane pinned to the bottom. `false` draws
   "the expanded pane in place inside the stack (the pre-0.45.0 behavior)"
   ([options](https://zellij.dev/documentation/options.html)). This spec builds the classic look.
2. **The corners in the sketch are right.** A one-row pane draws only its title line. `get_corner`
   swaps the top corners for bottom ones when the pane is below the expanded one
   ([`pane_boundaries_frame.rs`](https://github.com/zellij-org/zellij/blob/v0.46.1/zellij-server/src/ui/pane_boundaries_frame.rs)).
3. **Title, colour, indicators.** The title is at the left and, when too long, is cut in the MIDDLE
   with `[..]`. A collapsed row has the unselected frame colour. A scroll indicator can sit at the
   right of the line, and an exited command's status is drawn in it.
4. **Too little height.** `MIN_TERMINAL_HEIGHT` is 5, frame included. A pane joins a stack only
   while the expanded pane is taller than that; otherwise "Not enough room for another pane!"
   ([`stacked_panes.rs`](https://github.com/zellij-org/zellij/blob/v0.46.1/zellij-server/src/panes/tiled_panes/stacked_panes.rs)).
   Zellij refuses the pane; it has no second look to fall back to.
5. **Mouse.** A click anywhere on the line focuses that pane. The wheel goes to the pane under the
   pointer, a collapsed one included
   ([`mouse_handler.rs`](https://github.com/zellij-org/zellij/blob/v0.46.1/zellij-server/src/tab/mouse_handler.rs)).

### Remux

6. **The layout gives a stack one rect.** `compute_layout_inner` gives it to the active member
   (`layout.rs:1340`); `compute_stack_member_rects` gives it to every member (`1317`), and that is
   what sizes the PTYs (`daemon.rs:16721`). So a hidden pane already has the shown pane's size.
7. **The content rect is computed in more than one place.** `pane_content_rect`
   (`compositor.rs:392`) calls itself the one definition, but `apply_selection_highlight` (`294`) and
   `focused_rect_and_offsets` (`daemon.rs:18388`) repeat the insets by hand. Both copies look wrong in
   tmux style today: the highlight ignores a stack's bar, and the focused rect asks `tab.layout`, not
   the effective layout, so a fullscreen-zoomed stack member loses a row that is not there.
8. **The tree does not say "Monocle".** `MonocleLayout::build_tree` returns an ordinary
   `LayoutNode::Stack` (`layout.rs:197`). Only `Tab::layout_mode` tells. No other automatic layout
   builds a stack of several panes, and manual stacking ejects to Custom (`daemon.rs:10214`).
9. **A fullscreen zoom is a one-pane stack** (`Tab::effective_layout`, `session.rs:568`), so it never
   has rows. A float zoom keeps the real layout, with an empty slot under the box.
10. **`Resize*` ejects Monocle for nothing.** `eject_to_custom` runs before `layout.resize`, whose
    `bool` is ignored (`daemon.rs:10542`). Today only the label on the bar changes. With rows, a
    resize key in Monocle would also turn the strip into rows.
11. **Row clicks move what is under the pointer.** After a click on row `j`, that line is the new
    active pane's own frame line: its top border if the row was above, its bottom border if below.
    The release and any drag are hit-tested again on the new frame and resolve to
    `ClickTarget::Pane`. A tracking application would get a release with no press (`14115`), and a
    shell would start a selection (`15119`). A tab label stays where it is, so this is new.
12. **Labels win over border drags** (`14052`). A whole-width label on a stack's outermost line
    would remove one of the two lines a Zellij split can be dragged by, and both where two stacks meet.
13. **Covered labels are dropped whole.** Four `stack_regions.retain` calls (`13437`, `13894`,
    `15108`, `18346`) remove any label that overlaps a popup or float at all. `hit_test_with_popup`
    (`13626`) already tests the box first, so they only affect the part that is still visible.
14. **Member count starts to matter for size.** In Zellij style it does not today. The commands that
    change it call `resize_session_panes`, but the two tab-bar click arms (`14171`, `14340`) switch
    tab without it, while `TabGoto` calls it (`9939`).
15. **The client needs no change.** It gets cells and a `PaneRect`. `chrome` recolours a ring one
    cell outside that rect and checks its corners (`chrome/mod.rs:563`), which fits the expanded box.
    The sidebar edge test allows one cell of inset (`BORDER_INSET`, `1518`): a first member has no
    row above and a last one none below, and every other member has a server neighbour that way.
16. **`border_style` is seeded into each session and saved** (`session.rs:293`), so a config edit
    reaches only new sessions.
17. **There are no activity markers on panes.** `TabActivity` is drawn on the status bar only.
18. **View rendering shares** `draw_zellij_border`, `build_top_border_content`, `tab_strip_layout`,
    `draw_tmux_tab_bar` and `divider_at`. Popups and sidebars share `pane_content_rect`.

## Design

### Which look

```rust
pub enum StackStyle { Rows, Tabs }      // config
Tab::stack_style(&self, configured: StackStyle) -> StackStyle   // Tabs when layout_mode is Monocle
```

`layout_mode` decides, never the tree. A Custom tree that came from Monocle is hand-made, so it has
rows. Floating a pane does not change the answer.

### One geometry function

In `compositor.rs`, pure:

```rust
pub struct StackGeom { pub frame: Rect, pub content: Rect, pub above: u16, pub below: u16 }
pub fn stack_geom(border: &BorderStyle, look: StackStyle, slot: Rect, len: usize, active: usize) -> StackGeom
```

- **Rows apply when** the border is Zellij, `look` is `Rows`, `len > 1`, `slot.width >= 3` and
  `slot.height >= (len - 1) + 5`. Then `above = active`, `below = len - 1 - active`, `frame` is the
  slot without those rows, and `content` is `pane_content_rect(border, frame, false)`.
- **Otherwise** `above` and `below` are 0, `frame` is the slot, and `content` is today's
  `pane_content_rect(border, slot, len > 1)`.
- Member `i` has its row at `slot.y + i` above the active pane, or at
  `frame.y + frame.height + (i - active - 1)` below it. `StackGeom::row_y` is the only place that says so.

**The threshold is a 5-row box, 3 rows of content.** It is Zellij's own minimum (finding 4) and
matches `POPUP_MIN_INTERIOR_ROWS`. On an 80x24 terminal a full-height stack keeps rows up to 19
members, and one in an 11-row half up to 7. The fallback gives height back: one row under the
threshold, the content goes from 3 rows to `len + 1`. A border drag across it switches the look.

**Every member has the same content size.** It depends on `slot` and `len`, never on `active`; only
`y` moves. Sizing already covers hidden members (finding 6), so stepping through a stack resizes
nothing. Adding or removing a member changes the height by one row.

`layout.rs` does not change. A slot is still one rect, so splits, ratios, minimums and
`find_neighbor` stay as they are.

### Consumers that move to it

| Consumer | Where | Uses |
|---|---|---|
| `draw_zellij_panes` | `compositor.rs:835` | `frame`, `content`, rows |
| `draw_tmux_panes` | `1308` | `content` |
| `apply_selection_highlight` | `294` | `content`; its own insets go |
| `active_tab_content_sizes`, and through it `pane_home_allotment` | `daemon.rs:16725` | `content` size |
| float placeholder screen | `18246` | `content` size |
| rename cursor | `18371` | `frame` |
| `focused_rect_and_offsets` (the client's `PaneRect`, the cursor) | `18388` | `content`; its own insets go |
| `HitRegions::content` (reports, drags, menu anchor, `divider_at`) | `18511` | `content` |

`is_multi_stack` then has no caller outside this function. `pane_content_rect` keeps its signature
for popups, floats and sidebars. `on_pane_border` keeps the slot as its rect. Moving the two
hand-written copies also fixes the tmux errors of finding 7; each gets a test.

### Drawing

- **The expanded pane** goes through the unchanged `draw_zellij_border`, with `frame` and a ONE-entry
  stack holding its name. It looks like any lone pane: the title follows the border colour and
  `pane_label_*`. The mode colour is not on it; the bar shows the mode.
- **A title row** is a new `draw_stack_row`: `╭…╮` above, `╰…╯` below, `border_cell` in the inactive
  colour, and the label from `build_top_border_content`, again with one entry. So `tab_style` caps
  apply as they do to a lone title, when `pane_label_bg` is set.
- `tab_inactive_*` is used only by the strip and the tmux bar.
- A float leaves the slot's rows in place, all in the inactive colour.

### The setting

**Server config, read from `Config`, not saved per session.** Use `[appearance]`, beside
`border_style`; an edit needs `remux restart` and then applies to every session.

| Option | Verdict |
|---|---|
| Per client, like `tab_style` | No. The look sets the content height, and a pane has one PTY. Two clients with different values would need two heights |
| Per session, like `border_style` | No. It needs a saved field, and old sessions would ignore an edit (finding 16) |
| Server config, like `[zoom]` and `[layouts]` | Yes. All clients of a session see one frame. A remote's stacks follow the remote's config, as its borders do |

An unknown value of any type logs one warning and means `"rows"`. It is resolved by the field's
deserializer, over `any_as_text`: a serde enum error would fail the whole config, and an accessor
that warns would log on every frame.

**`PROTOCOL_VERSION` stays 33.** No message or field changes, and rows arrive as ordinary cells, so
an old client draws a new server's rows correctly.

### Mouse

A row adds one `StackRegion` for its label cells and one for the whole row, label first.
`ClickTarget` gains `StackRow { pane, label: bool }`. `StackLabel` stays for the strip and the bar.

| Event on a title row | Behaviour |
|---|---|
| Left press | focuses and expands that pane, through the same arm as `StackLabel` |
| ...off the label, on a line that borders a split | starts the border drag. A click there does nothing |
| Release and drag after a press that expanded a pane | swallowed: no report, no selection |
| Right press | that pane is focused and its menu opens, as on a label |
| Wheel | scrolls the stack's expanded pane, not the focused one, which may be in another slot |
| A selection dragged from content onto a row | clamps to the content edge and autoscrolls, as on a border |
| Outside a popup or float that covers part of the row | the visible part answers for its own pane |

- **The drag rule** is today's strip rule: the label wins, the rest of the line is the border.
  `divider_at` needs no change, because rows are not content. The rows' end cells stay grabbable for
  a vertical split. Where two stacks meet and both titles fill the line, only those end cells remain.
- **The swallow** is a `row_press: bool` on `ClientConnection`, set by such a press and cleared by the
  next one, by Attach and by Detach. The release and drag handlers test it before they hit-test.
- **The four `retain` calls go** (finding 13). The popup must still win inside its box.
- **The two tab-bar arms call `resize_session_panes`** after `goto_tab` (finding 14).

### Everything else

| With | Behaviour |
|---|---|
| `PaneFocus*`, `PaneStackNext/Prev` | unchanged: up or left is the previous row, down or right the next, then the spatial neighbour or a sidebar |
| `PaneStackInto*`, `PaneUnstack*`, `PaneStackAdd`, close | unchanged; they already resize, so the content moves by one row |
| `PaneMove*` in a stack | unchanged: `H`/`L` move along the stack, `J`/`K` take the pane out |
| `Resize*` that can move nothing (Monocle, or no split on that axis) | unchanged: it still ejects to Custom (finding 10), so in Monocle it also turns the strip into rows. See Open Questions |
| Keyboard resize, border drag | `MIN_PANE_SIZE` stays; a squeezed stack becomes a strip, and rows return with the height |
| Fullscreen zoom | no rows |
| Float zoom | rows stay; a press on one ends the float, then expands that pane |
| Popup | drawn over the rows; the PTY sizes do not change |
| Scrolled client | offsets are per pane and survive a row click, through the existing `repaint_scrolled_requester` |
| Restore, downgrade | nothing new is saved; the tree already is |
| `ToggleStyle` | the SESSION's border style decides, so rows turn into the tmux bar and back; it already resizes |
| Two clients | one frame at the smaller size, so both cross the threshold together |
| `pane_title`, rename | names come from the effective layout, already rendered per client. The rename cursor sits in the expanded pane's title |
| Long name | cut by `tab_label` with `…`, to the width of the slot |
| Empty name | the pane id, as in the strip (`display_tab_names`) |

### What a Views follow-up needs

`feat/view-stacks` builds on the strip and is not affected: the shared functions keep their
signatures and output. Rows in a View would need:

- the LOCAL server's setting in `ViewInfo`, which is a protocol bump, because the client cannot know it;
- `stack_geom` in place of that branch's content-rect function, so demand, cursor, selection and menu agree;
- rows in its `stack_bars`, and the swallow rule in the client's press state;
- the Monocle View's strip left alone.

### Decisions

| Question | Decision | Rationale |
|---|---|---|
| Where rows are computed | compositor, inside the slot | layout code and Views stay untouched |
| Monocle test | `layout_mode` | the tree cannot tell |
| Threshold | 5-row box | Zellij's own minimum |
| Too short | strip | refusing a pane, as Zellij does, would lose a working command |
| Long titles | cut at the end | matches every other remux title; Zellij cuts the middle |
| Row click area | whole row, label first | Zellij's target, without losing border drags |
| Wheel | expanded pane | a collapsed pane's scrollback cannot be seen |
| Classic or current Zellij look | classic, expanded in place. **Default, not confirmed by the user** | it is the look in the request; the pinned list could be a third value later |
| `Prefix p J/K` along the rows | keys unchanged. **Default, not confirmed by the user** | the keys mean the same under both styles |

## Tech Stack

Rust server; Python socket and `pexpect` + `pyte` harnesses. No new dependencies.

## Commands

```
cargo build
cargo test
cargo fmt --all --check
cargo clippy --all-targets --all-features -- -D warnings
cargo +1.97.0 clippy --all-targets --all-features -- -D warnings
python3 tests/frame/stack_rows.py [case ...]
python3 tests/pty/stack_rows.py [case ...]
```

Then every harness in "Existing harnesses", plus `frame/menu_force.py`, `frame/popup_terminal.py`,
`frame/mouse_two_client_size.py`, `frame/view_set_split_ratio.py`, `pty/view_border_parity.py`,
`pty/view_drag_resize.py`, `pty/view_zoom.py`, `pty/float_zoom.py`, `pty/sidebar_full_area_nav.py`
and `pty/pane_drag_resize.py`.

## Project Structure

| File | Change |
|---|---|
| `src/config/mod.rs` | `StackStyle`, its deserializer, the field; tests |
| `src/server/compositor.rs` | `StackGeom`, `stack_geom`, `draw_stack_row`, `StackRow`; `composite` takes the look; tests |
| `src/server/session.rs` | `Tab::stack_style`; tests |
| `src/server/daemon.rs` | the consumers above, the mouse rules, `row_press`, the tab-bar resize; `Rig` tests |
| `src/client/view.rs` | the `server_frame` test helper passes `Tabs`; nothing else |
| `tests/frame/stack_rows.py`, `tests/pty/stack_rows.py` | new |
| `config.sample.toml`, `README.md`, site `concepts.md`, `layouts.md`, `theme.md`, `config-reference.md` | the setting, the look, "needs `remux restart`" |
| `tests/pty/readme_shots.py` | `tabs` for the two chip shots; a new rows shot |
| `CLAUDE.md` | a paragraph: one geometry function, Monocle by mode, the swallow, harnesses |

## Code Style

Pure geometry in `compositor.rs`; the daemon only passes the look. Default is no comment.

```rust
let rows = look == StackStyle::Rows
    && *border == BorderStyle::ZellijStyle
    && len > 1
    && slot.width >= 3
    && usize::from(slot.height) >= len - 1 + MIN_ROWS_BOX;
```

## Testing Strategy

### Unit tests

- `stack_geom`: for lengths 1 to 8, every `active` and heights 0 to 30: the rows and the frame tile the
  slot exactly; the content size is the same for every `active`; the threshold holds at `len + 4` and
  not at `len + 3`; `Tabs` and tmux equal `pane_content_rect`.
- `composite`: corner glyphs and colours for first, middle and last active; long and empty names;
  capped titles; `Tabs` cell for cell equal to a literal expected strip.
- The existing band test (`compositor.rs:4450`) also runs its trees with rows.
- The tmux selection highlight starts under the bar; a zoomed tmux stack member's `PaneRect` has no bar.
- Config: both values, the default, an unknown string, a number. The last two keep other tables.
- `Tab::stack_style` for Monocle, Custom from Monocle, and a floated Monocle.

### Frame harness: `tests/frame/stack_rows.py` (run dirs `rmx-srows/<case>`)

Sizes come from `stty size` inside each pane, through `tests/pty/winch_report.sh`. Markers are
assembled by the pane's shell. Run dirs in both harnesses come from `run_dir` in `tests/rundirs.py`.

| Case | Assert |
|---|---|
| `look` | three members, each active in turn: row order, corners, one box |
| `sizes` | all members report the same size, two rows fewer than the same stack under `tabs` |
| `no_resize` | stepping and clicking through the stack adds no line to any size file |
| `members` | add, close, stack into, unstack: the size moves by one row each time, hidden members too |
| `threshold` | a height sweep over the boundary: rows at `len + 4`, strip at `len + 3`, sizes to match |
| `tabs` | `stack_style = "tabs"`: one strip, today's size |
| `unknown` | `"foo"` and `7`: rows, one warning, `border_style` still honoured |
| `monocle` | strip under both values; `PaneUnstackRight` then gives rows for the stack left behind |
| `click` | label, filler and end cell of an inner row each expand that pane |
| `stray` | `mouse_stub.sh` in the clicked pane: press, drag, release on its row write nothing to its file, with a barrier byte after. A shell there gets no selection |
| `border_drag` | a stack under a split: filler drags, label expands, the facing line drags; two stacks face to face |
| `wheel` | focus in another slot: the wheel on a row scrolls the stack's pane |
| `menu` | right press on a row: `ContextMenu` names that pane |
| `float_popup` | a row half under the box: its visible end ends the float and expands that pane; inside the box, the box wins |
| `zoom` | fullscreen has no rows; the tmux zoomed size is the full area |
| `toggle` | `ToggleStyle` both ways, and a session toggled against the config: bar, then rows, sizes to match |
| `two_clients` | a short second client turns both frames to the strip; rows return when it leaves |
| `titles` | two clients with different `PaneTitle` each read their own row titles; a rename shows on the row |
| `bg_tab` | a member added to a background tab, then a tab-bar click: every member has the new size |
| `restart` | `remux restart` keeps the stack and the rows |

### PTY harness: `tests/pty/stack_rows.py` (run dirs `rmx-srowsp/<case>`, `-r` for the fake remote)

| Case | Assert |
|---|---|
| `keys` | real keys build and walk a stack; typing reaches the expanded pane only; the cursor is in it |
| `click` | a real click with a left sidebar, so the content is offset |
| `visual` | Visual mode and a drag-selection stay in the box and copy its text |
| `sidebar_edge` | a bottom sidebar: `Alt+j` walks to the last row, then enters the sidebar; `Alt+k` returns |
| `sidebar_ring` | the box frame dims while a sidebar has the keyboard, and the rows do not change |
| `rename` | the cursor sits after the typed name in the box's title |
| `remote` | remote `tabs`, local `rows`: the remote's stack shows a strip |
| `view` | a View over panes of a rows stack: every cell draws as on `master` |

Every case in both: server and client alive, no `panicked at` in any log.

### Existing harnesses

| Harness | Change |
|---|---|
| `frame/tab_chip_style.py`, `frame/monocle_pills.py` (custom case), `frame/pane_stack_reorder.py`, `pty/tab_style_remote.py`, `pty/theme_roles_wired.py` | they test the strip: pin `stack_style = "tabs"` in the config of the server that draws it |
| `frame/pane_drag_resize.py` `stack_label` | the same pin; rows have their own case here |
| `frame/pane_stack_into.py`, `frame/pane_unstack.py`, `frame/stack_survives_rebuild.py` | keep the default. `boxes()` would count a `╭…╮` row as a box, so it must require `│` under the corner. The mover's expected size in `pane_stack_into` is one row less |
| `frame/stack_reveal_size.py` | keep the Monocle cases; add a Custom stack |
| `frame/scrolled_client_commands.py`, `frame/zoom_cleared_on_pane_create.py`, `frame/osc_titles.py` | no change expected; run them |
| `frame/tmux_zoom_stack_rows.py`, `pty/monocle_pills.py`, `frame/monocle_switch_pane.py` | must pass unedited |

### Proving the checks can fail

| # | Mutation | Must go red |
|---|---|---|
| 1 | size PTYs with the slot's content, not `stack_geom`'s | `sizes` |
| 2 | let the content height depend on `active` | unit; `no_resize` |
| 3 | threshold one lower | unit; `threshold` |
| 4 | decide Monocle from the tree | `monocle` |
| 5 | top corners on the rows below | `look` |
| 6 | drop `row_press` | `stray` |
| 7 | make the whole row a label | `border_drag` |
| 8 | test the divider before the label | `border_drag` |
| 9 | send the wheel to the focused pane | `wheel` |
| 10 | restore a `retain` | `float_popup` |
| 11 | read the config's border style, not the session's | `toggle` |
| 12 | build `PaneRect` from the slot | `visual`, `sidebar_ring`, `keys` |
| 13 | drop the tab-bar resize | `bg_tab` |
| 14 | use a plain serde enum | `unknown` |
| 15 | warn in an accessor | `unknown` (one warning) |
| 16 | use the server's names on rows | `titles` |
| 17 | `panic!` in `draw_stack_row` | the panic assertions |

A mutation script asserts that its target text occurs exactly once before it writes, and checks that
the build succeeded.

## Boundaries

**Always**: take frame, content and rows from `stack_geom`; use the session's border style; pass
`Tabs` where a View is compared; run every listed harness.

**Ask first**: a protocol change; a per-session or per-client setting; a key or default binding
change; changing the strip's look; rows in Views.

**Never**: a second content-rect formula; a log line per frame; an edit to `layout.rs` geometry; a
changed output from a function Views share; a hard-coded `protocol_version`; unasked commits;
`Co-Authored-By`; edits to the other `SPEC*.md` files.

## Success Criteria

1. With no config, a hand-made stack looks like the sketch, with any member active.
2. With `"tabs"`, and in Monocle under either value, the frame and sizes are today's.
3. Moving through a stack resizes no shell; every member's `stty size` equals its painted box.
4. A row click expands that pane and sends nothing to its application.
5. Every split can still be dragged by the filler or the facing line.
6. View harnesses pass unedited; `PROTOCOL_VERSION` is 33.
7. All gates are green and the seventeen mutations went red.

## Open Questions

None that block the build. Two were settled with defaults the user has not confirmed; they are marked
in the Decisions table.

1. **A resize key in Monocle** ejects to Custom although nothing can resize (finding 10), and with
   rows it also turns the strip into rows. The proposed fix is to eject only when `layout.resize`
   returns `true`, which also stops a no-op resize from ejecting the other automatic layouts. **Not
   built: the user has not agreed.** If agreed, it adds a `resize_eject` frame case (`ResizeRight` in
   Monocle stays `monocle` with a strip, `ResizeUp` in Columns stays `columns`, `ResizeRight` in
   Columns goes `custom` and moves the sizes) and the mutation "eject before the resize, as today".

## Build Order

One implementer, in sequence. The default stays `"tabs"` until task 6, so no earlier task changes what
a user without the setting sees, apart from the two tmux fixes.

"Gates" are the five cargo commands above. Every task ends with them green and with its mutations
(numbers from the table) seen red and restored. Commit only when the lead asks; one task is one commit.

### 1. One geometry function, no new look

- **Do**: add `stack_geom(border, slot, len, active)` returning `frame` and `content`, and move every
  consumer in the table to it. No rows, no look parameter yet, so nothing is unused.
- **Accept**: Zellij frames and sizes are unchanged. In tmux style the selection highlight starts under
  the bar, and a zoomed stack member's `PaneRect` is the full area; both tests fail on the old code.
- **Verify**: gates; `frame/tmux_zoom_stack_rows.py`, `frame/stack_reveal_size.py`, `frame/menu_force.py`,
  `frame/pane_drag_resize.py`, `frame/tab_chip_style.py`, `pty/float_zoom.py`, all unedited.
- **Files**: `src/server/compositor.rs`, `src/server/daemon.rs`.

### 2. The setting, sizing and drawing

- **Do**: `StackStyle` and its deserializer, default `Tabs` for now; `Tab::stack_style`; the look
  parameter, `above`, `below` and `row_y`; `draw_stack_row`. Create the frame harness.
- **Accept**: with `stack_style = "rows"`, the cases `look`, `sizes`, `no_resize` (stepping), `members`,
  `threshold`, `tabs`, `monocle`, `zoom`, `toggle`, `two_clients`, `titles` and `restart` pass, as do the
  geometry, drawing and config unit tests.
- **Verify**: gates; `python3 tests/frame/stack_rows.py` with those cases; mutations 1 to 5, 11, 16, 17.
- **Files**: `src/config/mod.rs`, `src/server/session.rs`, `src/server/compositor.rs`,
  `src/server/daemon.rs`, `src/client/view.rs` (test helper), `tests/frame/stack_rows.py`.

### 3. Clicking a row

- **Do**: the label and whole-row regions, `ClickTarget::StackRow`, the left and right press arms, the
  border-drag rule, `row_press`.
- **Accept**: `click`, `stray`, `border_drag`, `menu`, and the click half of `no_resize`.
- **Verify**: gates; those cases; `frame/pane_drag_resize.py`, `frame/menu_force.py`; mutations 6 to 8.
- **Files**: `src/server/compositor.rs`, `src/server/daemon.rs`, `tests/frame/stack_rows.py`.

### 4. Wheel, popup and float

- **Do**: the wheel rule; remove the four `retain` calls.
- **Accept**: `wheel` and `float_popup`; a press inside a popup or float never reaches a label or row
  under it, in both styles.
- **Verify**: gates; those cases; `frame/popup_terminal.py`, `pty/popup_terminal.py`, `pty/float_zoom.py`;
  mutations 9 and 10.
- **Files**: `src/server/daemon.rs`, `tests/frame/stack_rows.py`.

### 5. Tab-bar resize

- **Do**: `resize_session_panes` in the two tab-bar click arms. The resize key is not changed (Open
  Questions).
- **Accept**: `bg_tab`.
- **Verify**: gates; those cases; `frame/scrolled_client_commands.py`, `frame/layout_columns_rows.py`,
  `pty/layout_selector.py`, `pty/context_menu.py`; mutation 13.
- **Files**: `src/server/daemon.rs`, `tests/frame/stack_rows.py`.

### 6. Make rows the default

- **Do**: change the default, and edit the existing harnesses as their table says.
- **Accept**: with no config a hand-made stack has rows; `unknown` passes; the harnesses marked "must
  pass unedited" do.
- **Verify**: gates; `unknown`; every harness in "Existing harnesses"; mutations 14 and 15.
- **Files**: `src/config/mod.rs`, the harnesses in that table, `tests/frame/stack_rows.py`.

### 7. The real client

- **Do**: the PTY harness.
- **Accept**: all eight cases pass. No source change is expected; if one is needed, finding 15 was wrong,
  so report it before editing client code.
- **Verify**: `python3 tests/pty/stack_rows.py`; `pty/sidebar_full_area_nav.py`,
  `pty/view_border_parity.py`, `pty/view_drag_resize.py`; mutation 12.
- **Files**: `tests/pty/stack_rows.py`.

### 8. Docs and screenshots

- **Do**: the doc files in Project Structure; `tabs` for the chip shots and a new rows shot.
- **Accept**: each doc names the setting, its default, the Monocle and tmux exceptions, the fallback and
  `remux restart`; the sample config still parses with the line uncommented.
- **Verify**: `cargo test`; `python3 tests/pty/sample_config_starter.py`; look at the three images.
- **Files**: `config.sample.toml`, `README.md`, `CLAUDE.md`, site docs, `tests/pty/readme_shots.py`, images.

### 9. Final sweep

- **Do**: nothing new; fix only what this finds.
- **Accept**: every Success Criterion holds, and each of the seventeen mutations has a recorded red run.
- **Verify**: gates, then the full list under Commands against the final build. Parallel runs are fine:
  `run_dir` gives each its own directory. Re-run a timing failure alone before calling it a bug.
- **Files**: none expected.
