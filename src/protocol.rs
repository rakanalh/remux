use serde::{Deserialize, Serialize};

use crate::server::compositor::StatusInfo;
use crate::server::layout::FocusDirection;

/// Unique identifier for a pane within the server.
///
/// This is a plain `u64` alias (kept in sync with `server::layout::PaneId`) so
/// the wire types don't have to name that type. Note the module does depend on
/// `server::layout` for [`FocusDirection`] (used by the view resize/move
/// intents) — that direction is acyclic because `server::layout` itself only
/// depends on `serde`.
pub type PaneId = u64;

/// Unique identifier for a shared server-side View. Plain `u64` alias, matching
/// [`PaneId`]'s style.
pub type ViewId = u64;

/// Unique, per-view stable identifier for a View cell. Plain `u64` alias.
pub type CellId = u64;

/// Identifies which connection (from the *client's* perspective) a shared-view
/// cell's pane lives on. Mirrors the client's `ConnId`, but defined here so the
/// wire protocol carries no dependency on client internals. The server stores
/// and echoes it verbatim; it does not resolve remote descriptors itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConnDescriptor {
    /// The local server the client is directly attached to.
    Local,
    /// A named remote from the client's `[remotes]` config.
    Remote(String),
}

// ---------------------------------------------------------------------------
// Version handshake
// ---------------------------------------------------------------------------

/// The wire protocol version. Bump when a breaking change is made to the
/// framed message shapes exchanged between client and server.
///
/// Went 4 -> 6, skipping 5, deliberately. Two lines of work each bumped 4 -> 5
/// independently and with DIFFERENT message sets -- `ViewSetMaster` on master,
/// `SubscribeSessionTree`/`UnsubscribeSessionTree` on the sidebar branch. Two
/// peers both claiming 5 while speaking different wires would complete the
/// `Hello`/`Welcome` handshake and only then disagree, which is precisely what
/// this number exists to prevent. Merging the two therefore resolves to 6 so
/// that no build of either lineage can be mistaken for the merged protocol.
///
/// 6 -> 7: the file-manager sidebar plugin. Added `SpawnAuxPane`/`KillAuxPane`
/// and `AuxPaneSpawned` (all three removed again at 11), the `cwd`/`is_active`
/// session-tree fields those needed to follow the focused pane, and
/// [`ServerMessage::SessionBorderStyle`]. The session-tree fields stayed: the
/// `files` panel still follows the focused pane's directory, it just lists it
/// over the wire now instead of running a file manager in a PTY.
///
/// 7 -> 8: the agents sidebar plugin. Adds
/// [`ClientMessage::SubscribeAgents`]/[`ClientMessage::UnsubscribeAgents`] and
/// [`ServerMessage::AgentList`].
///
/// 8 -> 9: the built-in file-browser sidebar plugin, then called `browser` and
/// since renamed `files`. Adds
/// [`ClientMessage::ListDirectory`]/[`ServerMessage::DirectoryListing`] and
/// [`ClientMessage::OpenInSplit`]. (Recorded after the fact, so the list has no
/// gap where the next entry begins.)
///
/// 9 -> 10: the CLI subcommands. Adds [`ClientMessage::CliSpawn`] and
/// [`ServerMessage::CliSpawned`], the pair that lets a process INSIDE a pane ask
/// the server for a new one -- `remux split`, `remux new-tab`.
///
/// 10 -> 11: the two file panels merged into one. REMOVES
/// `ClientMessage::SpawnAuxPane`, `ClientMessage::KillAuxPane` and
/// `ServerMessage::AuxPaneSpawned` -- the aux-pane machinery existed solely to
/// host the old `files` plugin's `nnn`/`yazi`/`ranger`, and that plugin is gone;
/// the built-in browser took its name. A removal is exactly as breaking as an
/// addition in the direction that matters here: an old client sending
/// `SpawnAuxPane` to a new server gets a message the server cannot parse, so the
/// bump is what turns that into a refused handshake instead.
///
/// Added AT 11 without a bump: [`ServerMessage::DirectoryListing`]'s `home`, the
/// server's own home directory, which is what lets the `files` panel header say
/// `~/Work` instead of `/home/you/Work`. It is a `#[serde(default)]` field on an
/// existing message, so both directions still decode -- a new client reading an
/// old server's listing gets `None` and shows the full path, and an old client
/// reading a new server's listing ignores a key it does not know (nothing here
/// sets `deny_unknown_fields`). Neither peer can misparse the other, which is
/// the only thing this number is for. Pinned by
/// `directory_listing_home_round_trips_and_defaults`. The entry exists so that a
/// field with no ladder line does not read as an oversight.
///
/// 11 -> 12: folding an existing pane into a neighbour's stack. Adds
/// [`RemuxCommand::PaneStackIntoLeft`], [`RemuxCommand::PaneStackIntoRight`],
/// [`RemuxCommand::PaneStackIntoUp`] and [`RemuxCommand::PaneStackIntoDown`].
/// An old server cannot parse a `Command` carrying one of them, so the bump
/// turns that into a refused handshake on the new client.
///
/// 12 -> 13: moving a pane to another tab. Adds
/// [`RemuxCommand::PaneMoveToTabTarget`], which an old server cannot parse.
/// `feat/subagent-panes` also branched from master at 12 with its own message
/// changes, so whichever of the two merges second takes the next free number
/// instead of 13, for the reason the 4 -> 6 entry gives.
///
/// 13 also carries taking a pane out of its stack: [`RemuxCommand::PaneUnstackLeft`],
/// [`RemuxCommand::PaneUnstackRight`], [`RemuxCommand::PaneUnstackUp`] and
/// [`RemuxCommand::PaneUnstackDown`], added without a bump of their own. A
/// server built at 13 before them cannot decode a `Command` carrying one, and
/// the decode error ends that client's connection: `read_message` returns
/// `Err`, and the server disconnects the client instead of skipping the
/// message. Both sides report 13, so the handshake cannot catch this skew.
///
/// 13 -> 14: the `Columns` and `Rows` automatic layouts. Adds
/// `LayoutMode::Columns` and `LayoutMode::Rows`, which travel in
/// [`ViewInfo::layout`]; an old peer cannot decode a view carrying one.
///
/// 14 -> 15: [`ClientMessage::PaneTitle`], the client's naming template. An
/// old server cannot decode it and would drop the connection.
///
/// 15 -> 16: [`ClientMessage::TabStyle`], the client's tab chip caps. An old
/// server cannot decode it and would drop the connection.
///
/// 16 -> 17: moving a pane to another session. Adds `session` to
/// [`RemuxCommand::PaneMoveToTabTarget`]. The field is `#[serde(default)]` and
/// `RemuxCommand` does not set `deny_unknown_fields`, so an old server DECODES
/// the new body and ignores `session`: it moves the pane to a new tab in the
/// requester's OWN session when the user asked for another one. The bump makes
/// the new client refuse that server at the handshake instead.
///
/// 17 also carries `pane` on [`ClientMessage::CliSpawn`], for the same reason.
/// It decodes on a 16 server too, and that server ignores it and resolves the
/// session from the caller's `REMUX_SESSION`, which is stale for a pane moved
/// to another session. The failure is a new pane in the wrong session, not a
/// dropped connection, so only the handshake can catch it.
///
/// 17 -> 18: client-placed popup terminal. Adds [`ClientMessage::PopupSize`],
/// the interior the client wants for its foreground session's popups. An old
/// server cannot decode it and would drop the connection, so the bump turns that
/// into a refused handshake.
///
/// 18 also carries three `#[serde(default)]` riders, added without a bump of
/// their own because they decode both ways: `popup` on
/// [`ServerMessage::FullRender`] and [`ServerMessage::RenderDiff`] (the popup
/// layer, [`PopupCells`]), and `popup` on [`ClientMessage::MouseClick`],
/// [`ClientMessage::MouseDrag`] and [`ClientMessage::MouseScroll`]
/// (interior-local coordinates). They are self-gating: a server sends a layer
/// only to a client that has sent `PopupSize`, and a client sets the mouse flag
/// only while it holds a layer, so an old client on a new server never sees
/// either. The layer itself carries `pane_id`, and both frames carry
/// `live_popups`, the session's popup panes, both also `#[serde(default)]`.
///
/// Within 18, before any release, [`RemuxCommand::PopupToggle`] became a
/// newtype variant carrying an optional placement (a position and an optional
/// size), so its JSON changed from the bare `"PopupToggle"`. A client always
/// sends it with `None`, so the placement never crosses the wire. 18 also added
/// [`SessionEvent::SessionRenamed`], so a client keys its popup state by the
/// session's current name.
///
/// 18 also carries [`RemuxCommand::PaneToggleZoomFloat`] and
/// [`RemuxCommand::PaneToggleZoomFullscreen`], added without a bump
/// like the 13 commands above. An old server cannot decode it and drops the
/// connection, but a client sends one only when the user runs that action. The
/// zoom mode of a tab stays on the server (`Tab::zoom_mode`, `#[serde(default)]`)
/// and never crosses the wire.
///
/// 18 -> 19: the right-click context menu. Adds [`ClientMessage::RightClick`]
/// and [`ServerMessage::ContextMenu`]. Neither decodes on a 18 peer, and the
/// decode error ends the connection, so the bump turns that into a refused
/// handshake. The server alone decides whether a right press goes to the pane's
/// application or opens the menu, so a client cannot fall back to sending the
/// press as a left click on an old server.
///
/// 19 -> 20: agent messaging, developed as 17 -> 18 beside the popup and
/// context-menu bumps and renumbered when the two lines merged. So a
/// messaging build from before the merge and a popup build from master both
/// report 18 while speaking different protocols, and the handshake cannot
/// tell them apart: every machine must be rebuilt from the merged branch, not
/// only the ones that run messaging. Adds
/// [`ClientMessage::MsgSend`] and [`ClientMessage::MsgRead`] with their replies [`ServerMessage::MsgSent`] and
/// [`ServerMessage::MsgList`], [`ClientMessage::MsgAck`] with
/// [`ServerMessage::MsgAcked`], [`ClientMessage::AgentName`] with
/// [`ServerMessage::AgentNamed`], [`ClientMessage::AgentStatus`] with
/// [`ServerMessage::AgentStatusList`], and the additive `code` on
/// [`ServerMessage::Error`]. An old server cannot decode any of
/// them and would drop the connection. Later on the same branch, while it
/// was numbered 18 and before any release, `MsgSend` gained `defer`,
/// `timeout_ms` and `wait`, and `MsgSent` gained `timed_out` and
/// `final_state`, all `#[serde(default)]`, so an older build of that line and
/// a newer one still decode each other, as do [`AgentEntry`]'s `name` and
/// `unread`. [`ClientMessage::AgentWait`] and [`ServerMessage::AgentWaited`]
/// were added the same way while it was 18, with no bump: a messaging server
/// built before them cannot decode an `AgentWait` and drops that connection,
/// which is the skew 13 describes. Every build that reports 20 has all of
/// them. Remote messaging extended the line the same way, also at 18:
/// [`ClientMessage::PeerLink`] and [`ClientMessage::Ping`] with
/// [`ServerMessage::Pong`], [`ServerMessage::MsgInbound`] with
/// [`ClientMessage::MsgInboundAck`], and `MsgSend`'s `origin` and `req`,
/// `MsgSent`'s and `Error`'s `req`, and [`Message`]'s `origin`, all
/// `#[serde(default)]`. So did asking about a pane on another server: the
/// `req` of `AgentStatus`, `AgentWait`, `AgentStatusList` and `AgentWaited`,
/// and [`PaneStatusEntry`]'s `host`, also `#[serde(default)]`.
///
/// 20 -> 21: the layout switcher. Adds [`ClientMessage::ListLayouts`],
/// [`ServerMessage::LayoutList`] and [`RemuxCommand::LayoutSet`]. An old
/// server cannot decode the first or the last and would drop the connection.
/// Developed as 17 -> 18 and renumbered when it merged after the popup,
/// context-menu and messaging bumps.
///
/// 21 also carries `request` on `ListLayouts` and `LayoutList` and
/// `popup_open` on `LayoutList`, all `#[serde(default)]` and present in every
/// build that reports 21. `request` is the id that lets a switcher apply only
/// the reply to the open it is showing; `popup_open` lets it say why the list
/// is empty.
///
/// 21 -> 22: agent session restore. Adds [`ClientMessage::AgentSession`] and
/// its reply [`ServerMessage::AgentSessionStored`]. A 21 server cannot decode
/// the request and drops the connection, so the bump turns that into a
/// refused handshake for the upgraded client. Developed as 20 -> 21 and
/// renumbered when it merged after the layout switcher.
///
/// 22 -> 23: the layout switcher in a View. Adds
/// [`ClientMessage::ListViewLayouts`], answered with the existing
/// [`ServerMessage::LayoutList`], and [`ClientMessage::ViewSetLayout`]. A View's
/// layout is shared state on the local server, so choosing one by name needs a
/// server message; [`ClientMessage::ViewCycleLayout`] only steps. A 22 server
/// cannot decode either and drops the connection.
///
/// 23 -> 24: a View's zoom follows `[zoom]`. Adds `mode` to
/// [`ClientMessage::ViewToggleZoom`], [`ClientMessage::ViewReleaseFloat`], and
/// `zoom_mode` and `float_pct` to [`ViewInfo`]. A 23 server DECODES the new
/// `ViewToggleZoom` body and ignores `mode`, so a forced float would fill the
/// view; the bump makes the new client refuse that server at the handshake.
///
/// 24 -> 25: [`RemuxCommand::TabMoveToSession`]. A 24 server cannot decode the
/// command and drops the connection, so the bump turns that into a refused
/// handshake for the upgraded client.
///
/// 25 -> 26: [`RemuxCommand::PaneClear`], [`RemuxCommand::PaneClearScrollback`]
/// and [`ClientMessage::ClearPaneScrollback`]. A 25 server cannot decode any of
/// them and drops the connection.
///
/// 26 -> 27: Views survive a restart. Adds [`ClientMessage::ViewCellsVerified`],
/// a client's verdict on the remote cells a restore could not check. A 26
/// server cannot decode it and drops the connection. The fields added with it
/// ([`CellInfo`]'s `pending`, and the others the restore needs) are all
/// `#[serde(default)]`.
///
/// 27 -> 28: mirror mode. Adds [`ClientMessage::SetMirror`],
/// [`ClientMessage::Paste`], [`ClientMessage::PasteToPane`] and
/// [`ServerMessage::MirrorState`]. Under a mirror pin a plain
/// [`ClientMessage::Input`] reaches every pane of the pinned tab, and a 27
/// server has no pin: it would deliver the input to one pane while the user
/// believes every pane received it. The bump makes the new client refuse that
/// server at the handshake.
///
/// 28 -> 29: `hide_popup` on [`RemuxCommand::SessionSwitchPane`], set by a
/// View's "go to tab". A 28 server DECODES the command and drops the field, so
/// the user lands on the tab's popup and the next keys reach the popup's shell
/// instead of the pane asked for. The bump makes the new client refuse that
/// server at the handshake.
///
/// 29 -> 30: two more ways to open the pane menu. Adds
/// [`RemuxCommand::PaneMenu`] and `force_menu` on [`ClientMessage::RightClick`].
/// A 29 server cannot decode `PaneMenu` and drops the connection, and it
/// DECODES a `RightClick` and drops `force_menu`, so a press the user aimed at
/// remux would reach the pane's application. The bump makes the new client
/// refuse that server at the handshake.
///
/// 30 also carries `alone_in_tab` on [`ContextTarget::Pane`], `#[serde(default)]`
/// with no bump: an older server sends none and the client offers "Break into
/// new tab" for a lone pane, which the server refuses when it is the session's
/// only pane and otherwise only renumbers the tabs. Nothing is misdirected.
///
/// 30 -> 31: dragging the border between two View cells. Adds
/// [`ClientMessage::ViewSetSplitRatio`], which sets one split of a View's tree
/// by path: the relative `ViewResizeCell` cannot address a split that is no
/// cell's nearest ancestor, and its whole-percent steps cannot follow the
/// pointer. An older server cannot decode it and drops the connection.
///
/// 31 -> 32: a right-click menu for View cells. Adds `pane_id` on
/// [`ClientMessage::RightClick`] and [`ServerMessage::PaneRightUnclaimed`]. A
/// 31 server DECODES a pane-scoped `RightClick`, drops `pane_id` and treats it
/// as a press from a detached client, which does nothing: the application in
/// the cell never gets the click and the menu never opens. A `ViewInfo`'s
/// `zoom_mode` now names the configured `[zoom] mode` while nothing is zoomed,
/// so the menu can order its zoom rows; a 31 client reads it only while zoomed.
/// The bump makes the new client refuse that server at the handshake.
///
/// 32 -> 33: the `quota` panel. Adds [`ClientMessage::SubscribeQuota`],
/// [`ClientMessage::UnsubscribeQuota`], [`ClientMessage::RefreshQuota`] and
/// [`ServerMessage::QuotaReport`]. A 32 server cannot decode the subscription
/// and drops the connection.
///
/// 33 -> 34: stacks inside a View. Adds [`ClientMessage::ViewStackCell`] and
/// [`ClientMessage::ViewUnstackCell`]. A 33 server cannot decode them and drops
/// the connection.
///
/// 34 -> 35: the `master_left` and `master_right` layouts. A [`ViewInfo`]'s
/// `layout` carries a `position` on the `Master` mode. A 34 client DECODES it,
/// drops the field and draws the View as the centred master, so its cell sizes
/// and click targets are not the server's, with no error. The bump makes a 34
/// client refuse the new server at the handshake.
pub const PROTOCOL_VERSION: u32 = 35;

/// `text` as a paste to a pane whose bracketed-paste (2004) flag is `wrap`.
///
/// For a pane that asked for the markers, both markers are first removed from
/// the text itself. A paste carrying `ESC[201~` would otherwise end the paste
/// early in the receiving program, which then reads the rest as typed input,
/// Enter included; under mirror mode that reaches every pane at once. The
/// removal repeats until none is left, because removing one marker can join
/// the bytes around it into another. A pane that did not ask gets the text as
/// it is, because it reads every byte as typed input anyway.
///
/// Linear in the length of `text`: the server runs this for every receiving
/// pane under its `panes` lock, so a pasted run of markers must not cost more
/// than the paste itself.
pub fn bracketed_paste(text: &[u8], wrap: bool) -> Vec<u8> {
    const OPEN: &[u8] = b"\x1b[200~";
    const CLOSE: &[u8] = b"\x1b[201~";
    // The 7-bit markers, the 8-bit C1 CSI forms a terminal may honour too,
    // and those C1 forms as UTF-8, which is how a pasted string carries them.
    // A UTF-8 form ends with its 8-bit form, so it is tried first, or one
    // stray byte of it would be left behind.
    const MARKERS: [&[u8]; 6] = [
        OPEN,
        CLOSE,
        b"\xc2\x9b200~",
        b"\xc2\x9b201~",
        b"\x9b200~",
        b"\x9b201~",
    ];
    if !wrap {
        return text.to_vec();
    }
    let mut out = Vec::with_capacity(text.len() + OPEN.len() + CLOSE.len());
    out.extend_from_slice(OPEN);
    for &byte in text {
        out.push(byte);
        // A match must lie wholly after the leading OPEN, so it can never eat
        // it. One truncation per byte suffices: what precedes a marker was
        // not a marker's end when it was pushed.
        if byte == b'~' {
            if let Some(m) = MARKERS
                .iter()
                .find(|m| out.len() >= OPEN.len() + m.len() && out.ends_with(m))
            {
                out.truncate(out.len() - m.len());
            }
        }
    }
    out.extend_from_slice(CLOSE);
    out
}

/// Full build version string ("0.1.0+<githash>") used in Hello/Welcome so
/// version skew between rebuilt binaries is detectable. Falls back to
/// "<version>+unknown" when git metadata is unavailable (e.g. crates.io build).
pub fn build_version() -> String {
    format!("{}+{}", env!("CARGO_PKG_VERSION"), env!("REMUX_GIT_HASH"))
}

/// Whether two [`build_version`] stamps describe the SAME source tree.
///
/// The `-dirty` suffix is stripped from both sides first, because it does not
/// describe the source: `build.rs` appends it whenever `git status --porcelain`
/// is non-empty in the tree being built, and **`cargo install --git` touches
/// `Cargo.lock` in its own checkout**. So a machine installed with
/// `cargo install --force --git <url> --branch <b>` stamps `<hash>-dirty` while
/// a `--path` build of the very same commit stamps `<hash>`, and a whole-string
/// comparison called them different builds. That false positive is worse than a
/// missed skew: the warning it fires ("restart the server") cannot possibly fix
/// it, so the user restarts, sees it again, and learns to ignore the one message
/// that matters when the skew is real.
///
/// This is NOT the same as basing the check on [`PROTOCOL_VERSION`], which was
/// the standing candidate fix. That would make the check DEAD: the client
/// `bail!`s on a protocol mismatch during the handshake (both the local and the
/// remote dial path go through the same `handshake()`), so every server that is
/// connected at all necessarily agrees on the protocol. Same-protocol,
/// different-build skew -- a server rebuilt but not restarted -- is exactly what
/// is left to detect, and only the stamp can see it.
///
/// The residual blind spot is deliberate: two builds of the same commit, one
/// with real uncommitted edits, now compare equal. Detecting that would need the
/// stamp to carry a content hash of the working tree, and a false "you are out
/// of date" on every clean install costs more than a missed warning on a tree
/// the user is actively editing.
pub fn stamps_match(a: &str, b: &str) -> bool {
    fn clean(s: &str) -> &str {
        s.strip_suffix("-dirty").unwrap_or(s)
    }
    clean(a) == clean(b)
}

/// First frame sent by a connecting client, announcing its protocol/build.
///
/// FROZEN WIRE SHAPE — never rename/remove/retype existing fields; only add
/// `#[serde(default)]` optional fields. This is the one message exchanged
/// before version-compatible messaging is established, so a version skew must
/// be detectable here rather than crashing mid-session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Hello {
    pub protocol_version: u32,
    pub remux_version: String,
}

/// First frame sent by the server in response to a `Hello`.
///
/// FROZEN WIRE SHAPE — never rename/remove/retype existing fields; only add
/// `#[serde(default)]` optional fields. This is the one message exchanged
/// before version-compatible messaging is established, so a version skew must
/// be detectable here rather than crashing mid-session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Welcome {
    pub protocol_version: u32,
    pub remux_version: String,
}

// ---------------------------------------------------------------------------
// Client -> Server
// ---------------------------------------------------------------------------

/// Where a [`ClientMessage::CliSpawn`] puts the pane it asks for.
///
/// A separate enum from the server's internal `PanePlacement` on purpose: this
/// one is the CLI's vocabulary and only ever grows a variant when a *subcommand*
/// grows one, whereas `PanePlacement` also carries `Stack` and `Auto`, which no
/// command line names. Keeping them apart means adding a layout placement server
/// side is not automatically a wire change.
///
/// The split variants are named for the **OUTCOME**, not for the divider:
/// `SplitRight` puts the new pane to the right, `SplitBelow` puts it underneath.
/// This deliberately does NOT mirror
/// [`RemuxCommand::PaneSplitHorizontal`]/[`RemuxCommand::PaneSplitVertical`],
/// and the reason is worth keeping: "horizontal" names the DIVIDER in remux and
/// the ARRANGEMENT in tmux, so the same word means opposite geometry in the two
/// tools -- `split-window -h` gives a pane beside, `PaneSplitHorizontal` gives
/// one below. There is no side of that to be on. A name that says where the pane
/// LANDS cannot be read two ways at all, so the ambiguity is not resolved here,
/// it is absent. The mapping onto `PanePlacement` is one `match`, in
/// `handle_cli_spawn`, and it is the only place the two vocabularies meet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CliPlacement {
    /// The new pane goes to the RIGHT of the focused one.
    SplitRight,
    /// The new pane goes BELOW the focused one.
    SplitBelow,
    /// Create a new tab in the session, rather than splitting anything.
    NewTab,
}

/// What a right-click landed on, with the facts the client needs to decide
/// which menu items apply. The server has already moved focus to the pane or
/// tab, so the menu's commands act on it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ContextTarget {
    /// A pane, by content or by border.
    Pane {
        pane_id: PaneId,
        /// Whether the tab has a zoomed pane.
        zoomed: bool,
        /// The server's `[zoom] mode`, which `PaneToggleZoom` follows.
        zoom_mode: crate::config::ZoomMode,
        /// Whether the tab's layout is Monocle, where a fullscreen zoom is
        /// refused because every pane is already full-area.
        monocle: bool,
        /// Whether the pane is the only one in its tab, where breaking it out
        /// into a new tab is pointless or refused. An older server sends no
        /// value and the row stays offered; the server still refuses the move.
        #[serde(default)]
        alone_in_tab: bool,
    },
    /// A tab label in the status bar.
    Tab {
        tab_id: u64,
        index: usize,
        count: usize,
    },
}

/// Messages sent from a Remux client to the server over the Unix socket.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ClientMessage {
    /// Attach to an existing session by name.
    Attach { session_name: String },
    /// Detach from the currently attached session.
    Detach,
    /// Send raw input bytes to the active pane's PTY.
    Input { data: Vec<u8> },
    /// Notify the server that the client terminal was resized.
    Resize { cols: u16, rows: u16 },
    /// Execute a command (typically triggered from Normal-mode keybindings).
    Command(RemuxCommand),
    /// Create a new session, optionally inside a folder.
    CreateSession {
        name: String,
        folder: Option<String>,
    },
    /// Request the list of active sessions.
    ListSessions,
    /// Kill (destroy) a session by name.
    KillSession { name: String },
    /// Notify the server that the client's input mode changed.
    ModeChanged { mode: String },
    /// A mouse click at the given coordinates.
    ///
    /// `pane_id` selects the coordinate space and the routing (see
    /// [`MouseDrag`](ClientMessage::MouseDrag)): `None` = screen coordinates in
    /// the client's foreground session, `Some(id)` = content coordinates in that
    /// pane, routed by identity.
    ///
    /// `release` distinguishes the button going DOWN (`false`, the default and
    /// what an older client always means) from a button-UP that never moved. A
    /// gesture that moved reports its release through
    /// [`MouseDrag`](ClientMessage::MouseDrag) with `is_final`; one that did not
    /// has no drag to finalize, so the release arrives here. A mouse-tracking
    /// application needs both halves or it latches the button down forever.
    MouseClick {
        x: u16,
        y: u16,
        #[serde(default)]
        pane_id: Option<PaneId>,
        #[serde(default)]
        release: bool,
        /// `x`/`y` are interior-local to the popup layer the client holds, so
        /// the server targets the active tab's popup with no hit test. Only a
        /// client that was sent a [`PopupCells`] layer sets it.
        #[serde(default)]
        popup: bool,
    },
    /// A right-button press (`release: false`) or release at screen
    /// coordinates in the client's foreground session.
    ///
    /// The server routes it: a pane whose application asked for the mouse gets
    /// the button-2 report, and anything else answers the press with
    /// [`ServerMessage::ContextMenu`]. `popup` is as
    /// [`ClientMessage::MouseClick::popup`].
    ///
    /// `force_menu` is the client's verdict that the user held the configured
    /// `[mouse] menu_modifier`: the press opens the menu even over an
    /// application that tracks the mouse, and is never forwarded to it.
    RightClick {
        x: u16,
        y: u16,
        release: bool,
        #[serde(default)]
        popup: bool,
        #[serde(default)]
        force_menu: bool,
        /// `Some` for a View cell: `x`/`y` are content-relative to that pane,
        /// as in [`ClientMessage::MouseClick`]'s pane-scoped form, and a press
        /// the pane's application does not take is answered with
        /// [`ServerMessage::PaneRightUnclaimed`] instead of a menu.
        #[serde(default)]
        pane_id: Option<PaneId>,
    },
    /// A mouse drag selection from start to end coordinates.
    ///
    /// `pane_id` selects the coordinate space and the routing:
    /// - `None` (the default, and what an older client sends): screen
    ///   coordinates, resolved against the client's foreground session layout.
    /// - `Some(id)`: coordinates are **content-relative** to that pane's own
    ///   rendered grid (0-based, borders already subtracted), and the gesture is
    ///   routed by pane identity. This is what a View cell uses: a client
    ///   displaying a view is detached, so it has no foreground session for the
    ///   screen-coordinate path to resolve against.
    ///
    /// `#[serde(default)]` keeps the wire shape compatible in both directions —
    /// an older server decodes a new client's pane-scoped drag as `None`
    /// (session-scoped), which, since such a client is detached while in a view,
    /// no-ops in the handler rather than selecting in the wrong pane.
    MouseDrag {
        start_x: u16,
        start_y: u16,
        end_x: u16,
        end_y: u16,
        /// `true` when the mouse button was released (final drag event).
        is_final: bool,
        #[serde(default)]
        pane_id: Option<PaneId>,
        /// As [`ClientMessage::MouseClick::popup`].
        #[serde(default)]
        popup: bool,
    },
    /// A mouse wheel event at the given full-screen 0-based coordinates.
    /// `up` is true for wheel-up, false for wheel-down. The server decides
    /// whether to forward it to the pane's application or scroll remux.
    /// `popup` is as [`ClientMessage::MouseClick::popup`].
    MouseScroll {
        x: u16,
        y: u16,
        up: bool,
        #[serde(default)]
        popup: bool,
    },
    /// Request the scrollback content for the active pane (for search).
    RequestScrollback,
    /// Send search match info to the server for status bar display.
    SearchInfo { current: usize, total: usize },
    /// Request the full session tree (folders, sessions, tabs, panes).
    ListSessionTree,
    /// Subscribe to unsolicited [`ServerMessage::SessionTree`] pushes whenever
    /// the structure changes, instead of polling with `ListSessionTree`.
    ///
    /// Per-connection and independent of attachment, exactly like
    /// [`ClientMessage::SubscribePane`]: a client that has no session in the
    /// foreground still receives them. One `SessionTree` is sent immediately in
    /// answer, so a subscriber's panel is populated at once rather than staying
    /// blank until the next change. Dropped automatically when the connection
    /// goes away.
    SubscribeSessionTree,
    /// Stop receiving [`ServerMessage::SessionTree`] pushes. A no-op for a
    /// client that never subscribed.
    UnsubscribeSessionTree,
    /// Subscribe to unsolicited [`ServerMessage::AgentList`] pushes: the panes
    /// on this server that are running an AI coding agent, and what each one is
    /// doing.
    ///
    /// A SECOND subscription rather than a field on the session tree, because
    /// the two are dirtied by different things. The tree changes structurally --
    /// a few times a second at worst -- while agent state changes with pane
    /// OUTPUT. Folding them together would drive the tree's per-pane `/proc`
    /// sweep from every keystroke echo.
    ///
    /// Per-connection and independent of attachment, exactly like
    /// [`ClientMessage::SubscribeSessionTree`]. One `AgentList` is sent
    /// immediately in answer, so a subscriber's panel is populated at once.
    /// Dropped automatically when the connection goes away.
    SubscribeAgents,
    /// Stop receiving [`ServerMessage::AgentList`] pushes. A no-op for a client
    /// that never subscribed.
    UnsubscribeAgents,
    /// Subscribe to [`ServerMessage::QuotaReport`] pushes: how much of each
    /// coding agent's plan limits the account signed in on this server's
    /// machine has used.
    ///
    /// The server runs the agents' CLIs only while somebody is subscribed. The
    /// cached report is sent at once in answer, and only what is due is
    /// fetched, so a client that moves between machines does not start a run
    /// each time.
    SubscribeQuota,
    /// Stop receiving [`ServerMessage::QuotaReport`] pushes. A no-op for a
    /// client that never subscribed.
    UnsubscribeQuota,
    /// Fetch the quota now instead of at the next scheduled refresh. Ignored
    /// for a provider that was tried a few seconds ago, and for a client that
    /// is not subscribed.
    RefreshQuota,
    /// Ask for the layouts the requester's active tab can switch to. Answered
    /// with one [`ServerMessage::LayoutList`].
    ///
    /// The server answers because `[layouts]` is SERVER config: a client-side
    /// list would offer a layout the server refuses, and on a remote it would
    /// describe the wrong machine's config.
    ///
    /// `request` is echoed in the reply. A switcher closed and reopened before
    /// the first reply arrives has two requests in flight, and only the id
    /// tells it which reply belongs to the open it is showing.
    ListLayouts {
        #[serde(default)]
        request: u64,
    },
    /// How this client wants panes named: its `[appearance] pane_title`
    /// template, and the name it knows this server by.
    ///
    /// The server renders pane borders, the Monocle strip and the session tree
    /// it sends to this client with this template instead of its own, so a
    /// client viewing several servers sees one naming scheme on all of them.
    /// `template: None` is the built-in naming, not "use the server's". `host`
    /// is what `{host}` renders as: the remote's name in the client's config,
    /// empty for the local server. A client that never sends this (an older
    /// client, or the CLI) is named by the server's own template.
    PaneTitle {
        template: Option<String>,
        host: String,
    },
    /// How this client wants tab chips capped: its `[appearance.theme]
    /// tab_style`.
    ///
    /// Like [`ClientMessage::PaneTitle`], it governs the frames this server
    /// renders for this client, including which columns a click on a tab
    /// strip selects. A client that never sends this is drawn with the
    /// server's own `tab_style`.
    TabStyle {
        style: crate::config::theme::TabStyle,
    },
    /// The interior, in cells, this client wants for its foreground session's
    /// popup terminals.
    ///
    /// The client places and frames the popup itself, so the server only needs
    /// the size of the terminal inside it. The popup PTY is sized to the
    /// smallest interior any attached client asks for. Sending this also tells
    /// the server to deliver the popup as a [`PopupCells`] layer instead of
    /// drawing it into the frame. The answer is always a full render, because a
    /// client whose box moved has stale content under the old box.
    PopupSize { cols: u16, rows: u16 },
    /// Materialize a dormant (saved-but-not-live) session into a live session
    /// by name, reusing the startup restore path. Only meaningful when the
    /// server was started with `save_sessions = true` and
    /// `automatic_restore = false`.
    ResurrectSession { name: String },
    /// Scroll the focused pane by delta lines (positive = up/back, negative = down/forward).
    /// The server owns the scroll offset and clamps it to valid range.
    ScrollDelta { delta: i32 },
    /// Reset scroll to live view (offset 0).
    ScrollReset,
    /// Request scrollback info (total line count) for the active pane.
    RequestScrollbackInfo,
    /// Subscribe to a pane's rendered content, streamed regardless of which
    /// session/tab this client has in the foreground. Used by View cells that
    /// alias a real pane. `cols`/`rows` are the subscribing cell's desired size.
    ///
    /// `size_demand` distinguishes a cell that SHOWS the pane from one that only
    /// watches it:
    /// - `true` (a cell the view's layout draws): the cell demands the pane
    ///   reflow to `(cols, rows)` — it is folded into the pane's
    ///   min-across-viewers effective size, so the pane fits the cell.
    /// - `false` (a watch-only subscription: a cell hidden by the layout, a cell
    ///   whose pane is session-visible, or a pure observer): the content is
    ///   streamed but NO size constraint is imposed, so merely watching never
    ///   reflows the source pane.
    ///
    /// `#[serde(default)]` on `size_demand` means an older peer that omits it
    /// decodes as `false` (no constraint) — the safe direction.
    SubscribePane {
        pane_id: PaneId,
        cols: u16,
        rows: u16,
        #[serde(default)]
        size_demand: bool,
    },
    /// Stop receiving `PaneContent` for a previously subscribed pane.
    UnsubscribePane { pane_id: PaneId },
    /// Route raw input bytes to a pane by identity, independent of this
    /// client's foreground session/tab. Mirrors `Input`, but instead of
    /// resolving the target from the foreground focus it targets `pane_id`
    /// explicitly -- this is what a focused View cell uses to type into the
    /// real pane it aliases, wherever that pane actually lives.
    InputToPane { pane_id: PaneId, data: Vec<u8> },
    /// [`RemuxCommand::PaneClearScrollback`] for a pane named by identity,
    /// which is how a View cell clears the pane it aliases.
    ClearPaneScrollback { pane_id: PaneId },
    /// Pin (`on`) or unpin mirror mode for this client. While the pin names
    /// the active tab of the client's session and that tab shows no popup,
    /// every [`ClientMessage::Input`] from this client goes to every pane of
    /// that tab. The server answers every request with
    /// [`ServerMessage::MirrorState`] carrying the same `seq`, which is a
    /// per-connection counter the client increments on each request.
    ///
    /// `expect_tab` is the active tab the client believes it is arming, from
    /// its latest session tree. The server refuses an arm whose tab is no
    /// longer the active one, so a tab switch the client has not seen yet
    /// cannot pin a tab the user never looked at. `None` arms whatever tab is
    /// active.
    SetMirror {
        on: bool,
        seq: u64,
        #[serde(default)]
        expect_tab: Option<u64>,
    },
    /// Pasted text, UNWRAPPED. Sent instead of [`ClientMessage::Input`] while
    /// mirror mode is armed on a tab, because bracketed paste is per pane: the
    /// server wraps it in the 2004 markers separately for each receiver that
    /// asked for them. With no live pin it goes to the input target alone,
    /// wrapped for that pane.
    Paste { data: Vec<u8> },
    /// [`ClientMessage::Paste`] for one pane named by identity, which is how a
    /// mirrored View pastes into each cell's pane. The server that owns the
    /// pane wraps it by that pane's live 2004 flag, as it does for `Paste`.
    PasteToPane { pane_id: PaneId, data: Vec<u8> },
    /// List the contents of `path` **on this server's filesystem**.
    ///
    /// The `files` sidebar panel's one question. It goes over the wire rather
    /// than being a client-side `read_dir` because the panel follows the FOCUSED
    /// pane's directory, and that pane is routinely on a remote: a client-side
    /// listing would show the client's own `/home/you` and look entirely
    /// plausible while describing the wrong machine.
    ///
    /// `path` must be absolute, and the server ENFORCES it rather than trusting
    /// this sentence: a relative path would resolve against the server PROCESS's
    /// working directory -- whatever directory the daemon was started in -- and
    /// come back as a real, plausible listing of somewhere the client never
    /// asked about. It is refused as an ordinary `error` instead.
    ///
    /// It is echoed back VERBATIM in the answer, so a panel with a request in
    /// flight can tell its own reply from another panel's. Normalising it
    /// (resolving `..`) is the client's job for that reason -- a server that
    /// answered about a different path than it was asked about would break the
    /// match.
    ///
    /// Answered with [`ServerMessage::DirectoryListing`], including on failure:
    /// a listing that cannot be produced reports WHY rather than an empty list.
    ListDirectory { path: String },
    /// Open `path` in a new split of this client's attached session, running an
    /// editor.
    ///
    /// **The editor is resolved on the SERVER** (`command`, else the server's
    /// `$EDITOR`, else `vi`), because the editor has to exist where the FILE is.
    /// A client-side `$EDITOR` would name a binary installed on the client and
    /// absent from the remote holding the file.
    ///
    /// `command` is the panel's configured override; `None` means "whatever this
    /// server would use". `vertical` picks the split orientation, matching
    /// [`RemuxCommand::PaneSplitVertical`]/[`RemuxCommand::PaneSplitHorizontal`].
    ///
    /// This executes a program named partly by a client-supplied string, and
    /// that is deliberately not "hardened": a connected client can already
    /// [`Input`](ClientMessage::Input) arbitrary bytes into any pane's shell, so
    /// it can run anything it likes on this server already. This grants it
    /// nothing new. The reasoning is written down so nobody later either
    /// narrows it into uselessness or widens the trust boundary without
    /// noticing that it moved.
    OpenInSplit {
        path: String,
        #[serde(default)]
        command: Option<String>,
        #[serde(default)]
        vertical: bool,
    },
    /// Create a pane in `session` on behalf of a command line -- `remux split`,
    /// `remux new-tab` -- run from INSIDE a pane.
    ///
    /// The one message whose sender is not an attached client. Every other
    /// pane-creating message resolves its session from the CONNECTION, and a CLI
    /// invocation has none: it connects, sends this, reads the answer and exits
    /// without ever attaching. Hence the explicit `session` and `pane`, which the
    /// caller gets from the `REMUX_SESSION` and `REMUX_PANE` that
    /// [`Pty::spawn`](crate::server::pty::Pty) exported into its pane.
    ///
    /// **The session is the one holding `pane` now, else `session`.** Both
    /// variables are fixed at spawn time; the pane id stays true when the pane
    /// is moved to another session or its session is renamed, and the name does
    /// not.
    ///
    /// **The target is the session's ACTIVE TAB's FOCUSED pane, not the pane the
    /// caller is sitting in.** The identity picks the session; live focus picks
    /// the spot. This is tmux's behaviour, and it is the behaviour that survives
    /// the user moving focus after the calling process started.
    ///
    /// `argv` is the program and its arguments; **empty means the login shell**,
    /// exactly as an interactive split gets. `cwd` of `None` inherits the target
    /// pane's directory, as a split does.
    ///
    /// Like [`OpenInSplit`](ClientMessage::OpenInSplit), this runs a program
    /// named by the client, and for the same reason that is not a new grant: a
    /// connected client can already [`Input`](ClientMessage::Input) arbitrary
    /// bytes into any pane's shell. The trust boundary is the SOCKET, and it has
    /// not moved. Written down so nobody later narrows it into uselessness or
    /// widens it without noticing.
    ///
    /// Answered with [`ServerMessage::CliSpawned`] on success and
    /// [`ServerMessage::Error`] on failure, so the command can exit non-zero.
    CliSpawn {
        session: String,
        placement: CliPlacement,
        #[serde(default)]
        argv: Vec<String>,
        #[serde(default)]
        cwd: Option<String>,
        /// The caller's own pane, from its `REMUX_PANE`. It is an IDENTITY: it
        /// says which session holds the caller NOW, and a live pane wins over
        /// `session`, which was fixed when the pane was spawned. It never picks
        /// the spot; the session's focused pane still does.
        #[serde(default)]
        pane: Option<PaneId>,
    },
    /// Scroll a subscribed pane's own scroll view by `lines` (per-subscriber,
    /// by pane identity), independent of this client's foreground scroll. Used
    /// by a View cell's mouse wheel: the server adjusts a per-(client, pane)
    /// scroll offset, clamps it to the pane's scrollback, and streams a fresh
    /// `PaneContent` rendered at that offset back to this client only. `up`
    /// scrolls back into history, `!up` forward toward the live view.
    /// `x`/`y` are the wheel position in the pane's own **content** coordinates
    /// (0-based, borders already subtracted), the same space
    /// [`MouseDrag`](ClientMessage::MouseDrag) uses when `pane_id` is set. They
    /// matter only when the pane's application has mouse tracking on, in which
    /// case the wheel is forwarded to it as a mouse report at that position
    /// instead of scrolling remux's own view. `#[serde(default)]` keeps an older
    /// client's coordinate-less wheel decodable: it lands on the pane's
    /// top-left cell, which is the only place a position-less report can go.
    ScrollPane {
        pane_id: PaneId,
        up: bool,
        lines: u16,
        #[serde(default)]
        x: u16,
        #[serde(default)]
        y: u16,
    },

    // -- Shared View intents ------------------------------------------------
    // Client → server requests to mutate the server-owned shared-view registry.
    // Every mutation is followed by a `ViewList` broadcast to all clients, so
    // views are consistent across every connected terminal. `ViewCreate` also
    // gets a direct `ViewCreated { id }` ack to the requester.
    /// Create a new (empty, Grid-default) shared view named `name`.
    ViewCreate { name: String },
    /// Delete the view `id` (no-op if it doesn't exist).
    ViewDelete { id: ViewId },
    /// Rename view `id` to `name`.
    ViewRename { id: ViewId, name: String },
    /// Append cells aliasing the given `(connection, pane)` pairs to view `id`.
    ViewAddCells {
        id: ViewId,
        cells: Vec<(ConnDescriptor, PaneId)>,
        /// Remote name to the `state_id` this client last saw in that remote's
        /// `SessionTree`. Stored on each remote cell as its `origin`, so a
        /// restore can tell a remote that lost its state, and reissued the
        /// cell's pane id to another pane, from the one the cell was added on.
        #[serde(default)]
        remote_state_ids: std::collections::HashMap<String, String>,
    },
    /// Remove the cell `cell_id` from view `id`.
    ViewRemoveCell { id: ViewId, cell_id: CellId },
    /// Focus the cell `cell_id` within view `id`.
    ViewSetFocus { id: ViewId, cell_id: CellId },
    /// Cycle view `id` to the next automatic layout (dropping any custom tree).
    ViewCycleLayout { id: ViewId },
    /// Ask for the layouts view `id` can switch to. Answered with one
    /// [`ServerMessage::LayoutList`] carrying `request`, whose `layouts` are the
    /// automatic layouts `[layouts]` enables in [`ClientMessage::ViewCycleLayout`]'s
    /// order, never `custom`, and whose `popup_open` is always false. Both lists
    /// are empty for an unknown view.
    ListViewLayouts { request: u64, id: ViewId },
    /// Switch view `id` to the automatic layout `name`, dropping any custom tree
    /// as [`ClientMessage::ViewCycleLayout`] does. A disabled, unknown or
    /// `custom` name is refused and nothing is broadcast.
    ViewSetLayout { id: ViewId, name: String },
    /// Toggle focus-cell zoom for view `id`, releasing a zoom of either kind.
    /// `None` takes the mode from the server's `[zoom]`, because a View's zoom
    /// is shared state and a client's config may differ from the server's. In
    /// Monocle a fullscreen zoom is refused and nothing is broadcast.
    ViewToggleZoom {
        id: ViewId,
        #[serde(default)]
        mode: Option<crate::config::ZoomMode>,
    },
    /// A client's verdict on the pending Remote cells of view `id`, after it
    /// checked them against the remote: `live` cells stream, `dormant` cells
    /// wait for their session's resurrect, `gone` cells are removed, and a view
    /// left with no cell is deleted. Only a Remote cell still pending is
    /// touched, so the first verdict wins; anything else is ignored and
    /// broadcasts nothing.
    ViewCellsVerified {
        id: ViewId,
        #[serde(default)]
        live: Vec<CellId>,
        #[serde(default)]
        dormant: Vec<CellId>,
        #[serde(default)]
        gone: Vec<CellId>,
    },
    /// End view `id`'s float zoom, if it has one, leaving a fullscreen zoom
    /// alone. Unlike a toggle it cannot take a zoom, so a press that crosses
    /// another client's release does not float the cell again.
    ViewReleaseFloat { id: ViewId },
    /// Switch view `id` to the Master layout and promote its focused cell into
    /// the master slot (dropping any custom tree). The view's own `focused` is
    /// authoritative -- focus is server-owned and set by `ViewSetFocus` -- so no
    /// cell id travels, mirroring `ViewToggleZoom`.
    ViewSetMaster { id: ViewId },
    /// Resize the cell `cell_id` in view `id` by `amount` percent toward `dir`.
    ViewResizeCell {
        id: ViewId,
        cell_id: CellId,
        dir: FocusDirection,
        amount: u16,
    },
    /// Set the ratio of the split at `path` in view `id`'s tree, ejecting an
    /// automatic layout to a custom one. `direction` must be the split's, and
    /// `first_cells` / `second_cells` the cells under its two children in any
    /// order, so a path read off a tree that has since changed is refused.
    ViewSetSplitRatio {
        id: ViewId,
        path: Vec<bool>,
        direction: crate::server::layout::Direction,
        first_cells: Vec<CellId>,
        second_cells: Vec<CellId>,
        ratio: f32,
    },
    /// Move the cell `cell_id` of view `id` into the stack of cell `target`, as
    /// its shown member, and focus it. The client picks `target`, because which
    /// cell is beside another depends on that terminal's geometry.
    ViewStackCell {
        id: ViewId,
        cell_id: CellId,
        target: CellId,
    },
    /// Take the cell `cell_id` of view `id` out of the stack it shares, into a
    /// slot of its own on the `dir` side, and focus it.
    ViewUnstackCell {
        id: ViewId,
        cell_id: CellId,
        dir: FocusDirection,
    },
    /// Move the cell `cell_id` in view `id` toward `dir`: along the stack it
    /// shares, then out of it, or else swap with the spatial neighbor, or
    /// relocate to that edge.
    ViewMoveCell {
        id: ViewId,
        cell_id: CellId,
        dir: FocusDirection,
    },
    /// Leave a message in a pane's mailbox. Nothing here names the sender:
    /// the server attributes it to the pane the connecting process runs in,
    /// and refuses the send (`sender_unverified`) when it cannot.
    ///
    /// Answered with [`ServerMessage::MsgSent`], or [`ServerMessage::Error`]
    /// carrying a `code`.
    MsgSend {
        to: Address,
        body: String,
        deliver: Deliver,
        #[serde(default)]
        reply_to: Option<MsgRef>,
        /// The caller's `$REMUX_PANE`. Logged when it disagrees with the
        /// attribution and never used for anything else: a stale or
        /// overridden variable is exactly how a message arrives from the
        /// wrong pane.
        #[serde(default)]
        pane_hint: Option<PaneId>,
        /// For `Submit` and `Auto`: while the agent is waiting on its user,
        /// keep the message queued until it is not, rather than answering
        /// `agent_blocked` at once. Bounded by `timeout_ms`.
        #[serde(default)]
        defer: bool,
        /// How long a deferred submit may wait, and how long `wait` watches,
        /// in milliseconds from when the message is sent. `None` is the
        /// server's default; the server caps it.
        #[serde(default)]
        timeout_ms: Option<u64>,
        /// For `Submit` and `Auto`: once the message is submitted, answer
        /// only when the agent's turn has ended, with the state it ended in
        /// (`MsgSent::final_state`), or `agent_prompt_stalled` when the agent
        /// shows no sign of taking it up.
        #[serde(default)]
        wait: bool,
        /// The sender on the server that forwarded this message. Honoured on
        /// a [`ClientMessage::PeerLink`] connection only, and refused
        /// `origin_not_allowed` on any other.
        #[serde(default)]
        origin: Option<Origin>,
        /// A correlation id the answer echoes, for a connection that has
        /// several sends in flight at once.
        #[serde(default)]
        req: Option<u64>,
    },
    /// Read a mailbox: `pane`'s, or the caller's own when `pane` is `None`.
    /// A mailbox that is not the caller's own is only peeked, whatever `peek`
    /// says, so that looking at a teammate's mail never marks it read.
    ///
    /// Answered with [`ServerMessage::MsgList`], or [`ServerMessage::Error`].
    MsgRead {
        #[serde(default)]
        pane: Option<PaneId>,
        #[serde(default)]
        all: bool,
        #[serde(default)]
        peek: bool,
        #[serde(default)]
        wait_ms: Option<u64>,
        /// See [`ClientMessage::MsgSend::pane_hint`].
        #[serde(default)]
        pane_hint: Option<PaneId>,
    },
    /// Mark messages Read without returning their bodies, in `pane`'s
    /// mailbox or the caller's own: the messages named by `ids`, or every
    /// Queued one when `all` is set. Naming nothing marks nothing, so a
    /// dropped argument never clears a mailbox, and `all` with `ids` is
    /// refused `bad_request`. Unlike a read, naming another pane DOES mark:
    /// this is the one explicit way to clear mail that is not yours.
    ///
    /// Answered with [`ServerMessage::MsgAcked`], or [`ServerMessage::Error`].
    MsgAck {
        #[serde(default)]
        pane: Option<PaneId>,
        #[serde(default)]
        ids: Vec<MsgId>,
        #[serde(default)]
        all: bool,
        /// See [`ClientMessage::MsgSend::pane_hint`].
        #[serde(default)]
        pane_hint: Option<PaneId>,
    },
    /// Give a pane an agent name, the address other panes send to; `None`
    /// clears it. The caller's own pane, or `pane` for a caller outside any
    /// pane. A pane naming ANOTHER pane is refused `bad_address`: a name is
    /// how mail finds an agent, and one agent renaming another would redirect
    /// its mail.
    ///
    /// Answered with [`ServerMessage::AgentNamed`], or [`ServerMessage::Error`].
    AgentName {
        name: Option<String>,
        #[serde(default)]
        pane: Option<PaneId>,
        /// See [`ClientMessage::MsgSend::pane_hint`].
        #[serde(default)]
        pane_hint: Option<PaneId>,
    },
    /// The panes worth listing: every agent, every named pane and every pane
    /// with mail, or only `target`.
    ///
    /// Answered with [`ServerMessage::AgentStatusList`], or
    /// [`ServerMessage::Error`].
    AgentStatus {
        #[serde(default)]
        target: Option<Address>,
        /// Set by a server forwarding the request over a peer link, and
        /// echoed in the answer, as [`ClientMessage::MsgSend`]'s is.
        #[serde(default)]
        req: Option<u64>,
    },
    /// Wait until `target`'s agent is in `state`, for at most `timeout_ms`
    /// (`None` is the server's default; the server caps it).
    ///
    /// Answered with [`ServerMessage::AgentWaited`] at once when the agent is
    /// already in `state`, else when it gets there or the time runs out; or
    /// with [`ServerMessage::Error`]: `agent_not_ready` when the target is
    /// not running an agent, or stops running one, and `no_such_target` when
    /// it is not a live pane, or closes.
    AgentWait {
        target: Address,
        state: AgentState,
        #[serde(default)]
        timeout_ms: Option<u64>,
        /// As [`ClientMessage::AgentStatus`]'s `req`.
        #[serde(default)]
        req: Option<u64>,
    },
    /// Declare this connection a link from the server named `name`, which
    /// forwards its panes' messages with their [`Origin`]. Accepted only from
    /// a relay under a root-owned sshd; a refusal is an [`ServerMessage::Error`]
    /// and the connection stays an ordinary one. `ping_ms` is how often the
    /// declaring server pings.
    PeerLink {
        name: String,
        #[serde(default = "default_ping_ms")]
        ping_ms: u64,
    },
    /// Answered with [`ServerMessage::Pong`] carrying the same `nonce`. Since
    /// a connection is answered in order, a pong also says that every request
    /// sent before the ping has been answered.
    Ping { nonce: u64 },
    /// The answer to a [`ServerMessage::MsgInbound`] with the same `req`,
    /// from the server that dialled the link: the id it stored the message
    /// under and the pane it went to, or the `code` and `message` it was
    /// refused with. `pane_id` because only the receiver can say which pane a
    /// name meant.
    MsgInboundAck {
        req: u64,
        #[serde(default)]
        id: Option<MsgId>,
        #[serde(default)]
        pane_id: Option<PaneId>,
        #[serde(default)]
        code: Option<String>,
        #[serde(default)]
        message: Option<String>,
    },
    /// A pane's agent names the session it is running, so that a restore can
    /// resume it. Attributed to the SENDER's pane; `pane_hint` is
    /// `$REMUX_PANE`, logged when it disagrees and never trusted.
    ///
    /// Answered with [`ServerMessage::AgentSessionStored`], or
    /// [`ServerMessage::Error`].
    AgentSession {
        agent: String,
        reference: AgentSessionRef,
        /// The agent's session-start source: `startup`, `resume`, `clear`,
        /// `compact`, `fork`, `new` or `select`.
        #[serde(default)]
        source: Option<String>,
        /// Another pane, `%N`: only from outside every pane.
        #[serde(default)]
        pane: Option<PaneId>,
        #[serde(default)]
        pane_hint: Option<PaneId>,
    },
}

fn default_ping_ms() -> u64 {
    15_000
}

/// Who sent a message, as the server that forwarded it saw them. The
/// receiving server stores the sender under the name the LINK declared,
/// never `host`, which it only checks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Origin {
    pub host: String,
    pub pane_id: PaneId,
    pub name: Option<String>,
    pub session: String,
    /// The forwarding server's id for the message, which a reply names in
    /// its `reply_to`.
    pub id: MsgId,
}

// ---------------------------------------------------------------------------
// Server -> Client
// ---------------------------------------------------------------------------

/// Messages sent from the Remux server to a connected client.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ServerMessage {
    /// Full screen render (sent on attach or after a major layout change).
    FullRender {
        cells: Vec<Vec<RenderCell>>,
        cursor_x: u16,
        cursor_y: u16,
        cursor_visible: bool,
        cursor_style: u8,
        /// The focused pane's rectangle in the composited buffer.
        focused_pane_rect: Option<PaneRect>,
        /// Whether the focused pane has application cursor keys (DECCKM) active.
        #[serde(default)]
        application_cursor_keys: bool,
        /// Whether the focused pane has asked for bracketed paste (mode 2004),
        /// so the client wraps a paste in `ESC[200~`/`ESC[201~` only for a pane
        /// that wants them.
        ///
        /// The default is `true`, and it does NOT mean "the mode is on" -- it
        /// means "this server is too old to tell us, so behave exactly as it did
        /// before". Defaulting to `false` would trade a latent bug for a live
        /// regression: an un-upgraded server would silently stop bracketing for
        /// every zsh/bash user, which is the case that works today.
        ///
        /// No `PROTOCOL_VERSION` bump: the field decodes both ways, the same
        /// reasoning `DirectoryListing::home` records for being added at 11.
        #[serde(default = "default_true")]
        bracketed_paste: bool,
        /// Index in the combined scrollback+grid buffer of the first displayed line.
        #[serde(default)]
        viewport_top: usize,
        /// How far the viewport is scrolled back from the live tail, in lines;
        /// 0 means the client is watching the live tail.
        ///
        /// **Not derivable from `viewport_top`.** That field is an absolute line
        /// index, so at maximum scroll (`scroll_offset == max_scroll_offset()`,
        /// i.e. the first line of history is the top visible row) it is exactly
        /// `0` -- byte-identical to what the live tail reports. A client that
        /// inferred "am I scrolled?" from it was blind at precisely the maximum,
        /// and so never asked to return to the tail.
        #[serde(default)]
        scroll_offset: usize,
        /// What the frame's last row shows, for a client that draws the status
        /// bar itself (see [`StatusInfo`]). `None` from a server too old to
        /// send it; that client then shows the frame's own last row.
        ///
        /// No `PROTOCOL_VERSION` bump: the field decodes both ways, the same
        /// reasoning `DirectoryListing::home` records for being added at 11.
        #[serde(default)]
        status: Option<StatusInfo>,
        /// The popup terminal's layer, for a client that sent
        /// [`ClientMessage::PopupSize`]; `None` when no popup is visible.
        /// Boxed so the frame variants stay small enough for the client's
        /// `Incoming` queue; the wire encoding is the same as unboxed.
        #[serde(default)]
        popup: Option<Box<PopupCells>>,
        /// The pane ids of every popup the session has, visible or hidden, so
        /// a client can forget what it keeps about a popup that is gone.
        #[serde(default)]
        live_popups: Vec<PaneId>,
        /// Whether the active tab shows a float zoom. The server draws the box
        /// into the frame, so the client cannot see it there; it needs the flag
        /// to treat a press it answers itself (a sidebar, the bar's tail) as
        /// outside the box, as it does for a popup. An older server sends none,
        /// which reads as no float.
        #[serde(default)]
        float_zoom: bool,
    },
    /// Incremental render update (diff from previous frame).
    RenderDiff {
        changes: Vec<CellChange>,
        cursor_x: u16,
        cursor_y: u16,
        cursor_visible: bool,
        cursor_style: u8,
        /// The focused pane's rectangle in the composited buffer.
        focused_pane_rect: Option<PaneRect>,
        /// Whether the focused pane has application cursor keys (DECCKM) active.
        #[serde(default)]
        application_cursor_keys: bool,
        /// Whether the focused pane has asked for bracketed paste (mode 2004),
        /// so the client wraps a paste in `ESC[200~`/`ESC[201~` only for a pane
        /// that wants them.
        ///
        /// The default is `true`, and it does NOT mean "the mode is on" -- it
        /// means "this server is too old to tell us, so behave exactly as it did
        /// before". Defaulting to `false` would trade a latent bug for a live
        /// regression: an un-upgraded server would silently stop bracketing for
        /// every zsh/bash user, which is the case that works today.
        ///
        /// No `PROTOCOL_VERSION` bump: the field decodes both ways, the same
        /// reasoning `DirectoryListing::home` records for being added at 11.
        #[serde(default = "default_true")]
        bracketed_paste: bool,
        /// Index in the combined scrollback+grid buffer of the first displayed line.
        #[serde(default)]
        viewport_top: usize,
        /// How far the viewport is scrolled back from the live tail, in lines;
        /// 0 means the client is watching the live tail.
        ///
        /// **Not derivable from `viewport_top`.** That field is an absolute line
        /// index, so at maximum scroll (`scroll_offset == max_scroll_offset()`,
        /// i.e. the first line of history is the top visible row) it is exactly
        /// `0` -- byte-identical to what the live tail reports. A client that
        /// inferred "am I scrolled?" from it was blind at precisely the maximum,
        /// and so never asked to return to the tail.
        #[serde(default)]
        scroll_offset: usize,
        /// As [`ServerMessage::FullRender::status`].
        #[serde(default)]
        status: Option<StatusInfo>,
        /// As [`ServerMessage::FullRender::popup`].
        #[serde(default)]
        popup: Option<Box<PopupCells>>,
        /// The pane ids of every popup the session has, visible or hidden, so
        /// a client can forget what it keeps about a popup that is gone.
        #[serde(default)]
        live_popups: Vec<PaneId>,
        /// Whether the active tab shows a float zoom. The server draws the box
        /// into the frame, so the client cannot see it there; it needs the flag
        /// to treat a press it answers itself (a sidebar, the bar's tail) as
        /// outside the box, as it does for a popup. An older server sends none,
        /// which reads as no float.
        #[serde(default)]
        float_zoom: bool,
    },
    /// Optimized scroll render: shift content within a pane rect and render
    /// only the new rows that appeared.
    ScrollRender {
        /// Pane content area to scroll within.
        pane_x: u16,
        pane_y: u16,
        pane_width: u16,
        pane_height: u16,
        /// Rows to scroll. Positive = content moves UP (new rows at top).
        /// Negative = content moves DOWN (new rows at bottom).
        delta: i16,
        /// The new rows to render. Length = abs(delta).
        new_rows: Vec<Vec<RenderCell>>,
        cursor_x: u16,
        cursor_y: u16,
        cursor_visible: bool,
        cursor_style: u8,
        focused_pane_rect: Option<PaneRect>,
        application_cursor_keys: bool,
        /// Whether the focused pane has asked for bracketed paste (mode 2004),
        /// so the client wraps a paste in `ESC[200~`/`ESC[201~` only for a pane
        /// that wants them.
        ///
        /// The default is `true`, and it does NOT mean "the mode is on" -- it
        /// means "this server is too old to tell us, so behave exactly as it did
        /// before". Defaulting to `false` would trade a latent bug for a live
        /// regression: an un-upgraded server would silently stop bracketing for
        /// every zsh/bash user, which is the case that works today.
        ///
        /// No `PROTOCOL_VERSION` bump: the field decodes both ways, the same
        /// reasoning `DirectoryListing::home` records for being added at 11.
        #[serde(default = "default_true")]
        bracketed_paste: bool,
        /// Index in the combined scrollback+grid buffer of the first displayed line.
        #[serde(default)]
        viewport_top: usize,
        /// How far the viewport is scrolled back from the live tail, in lines;
        /// 0 means the client is watching the live tail.
        ///
        /// **Not derivable from `viewport_top`.** That field is an absolute line
        /// index, so at maximum scroll (`scroll_offset == max_scroll_offset()`,
        /// i.e. the first line of history is the top visible row) it is exactly
        /// `0` -- byte-identical to what the live tail reports. A client that
        /// inferred "am I scrolled?" from it was blind at precisely the maximum,
        /// and so never asked to return to the tail.
        #[serde(default)]
        scroll_offset: usize,
    },
    /// Response to a `ListSessions` request.
    SessionList { sessions: Vec<SessionListEntry> },
    /// An error response. `code` is a stable, machine-readable name for the
    /// failure (`no_such_target`, `sender_unverified`, ...); `message` is for
    /// people. `None` from an older server and from the errors that predate
    /// codes.
    Error {
        message: String,
        #[serde(default)]
        code: Option<String>,
        /// The `req` of the request this answers, when it carried one.
        #[serde(default)]
        req: Option<u64>,
    },
    /// Asynchronous session event notification.
    Event(SessionEvent),
    /// Request the client to copy data to the system clipboard via OSC 52.
    CopyToClipboard { data: String },
    /// Answer to a [`ClientMessage::RightClick`] that opens a context menu, or
    /// to [`RemuxCommand::PaneMenu`]. `x`/`y` are the screen coordinates of the
    /// press, as the client sent them, or the anchor the server chose for a menu
    /// opened by `PaneMenu`.
    ContextMenu {
        x: u16,
        y: u16,
        target: ContextTarget,
    },
    /// Answer to a pane-scoped [`ClientMessage::RightClick`] press that the
    /// pane's application did not take, so the client may open its own menu.
    /// `x`/`y` echo the request. Not a [`ServerMessage::ContextMenu`], whose
    /// client arm opens a tab's pane menu, which a reply that outlives the View
    /// would do for the wrong pane.
    PaneRightUnclaimed { pane_id: PaneId, x: u16, y: u16 },
    /// Response to a `RequestScrollback` request with the pane's text content.
    ScrollbackContent { lines: Vec<String> },
    /// Response to a `RequestScrollbackInfo` request with the total line count.
    ScrollbackInfo { total_lines: usize },
    /// The border style the server composites the client's newly attached
    /// session with.
    ///
    /// Sent on every successful `Attach`, BEFORE that attach's first frame.
    /// `Session::border_style` is per-session SERVER state that the server's own
    /// `ToggleStyle` handler flips, while the client's copy -- the one that
    /// frames the sidebars -- is seeded once from `appearance.border_style` and
    /// was never re-learned. Two reachable consequences, both on default
    /// keybindings: toggle, detach, reattach, and the panes come back in tmux
    /// style while the sidebar is still framed in zellij; or toggle in one
    /// session and switch to another, and they disagree the other way round.
    /// This is the message that lets an attach resync them.
    SessionBorderStyle { style: crate::config::BorderStyle },
    /// Answer to a successful [`ClientMessage::CliSpawn`]: the id of the pane
    /// that was created.
    ///
    /// Failure is reported as [`ServerMessage::Error`] instead, carrying a
    /// human sentence that NAMES the session it could not find, and the pane
    /// when one was sent. The failure it explains is a caller whose pane is gone
    /// AND whose `REMUX_SESSION` names no session, such as a process that
    /// outlived its pane after the session was renamed; "not found" without the
    /// names explains nothing.
    ///
    /// The id is not currently used by any caller; `remux split` prints nothing
    /// on success. It is here because the alternative -- a bare ack -- makes
    /// "which pane did I just get?" a wire change rather than a client change,
    /// and a script that wants to send the new pane input needs the answer.
    CliSpawned { pane_id: PaneId },
    /// The answer to a [`ClientMessage::MsgSend`] that was stored.
    MsgSent {
        id: MsgId,
        to: Resolved,
        delivery: Delivery,
        /// Why `delivery` is not what was asked for, when it is not.
        #[serde(default)]
        reason: Option<String>,
        /// The submit ran out of time before it could be typed, and `reason`
        /// is what it was waiting on. For a submitted message sent with
        /// `wait`: the wait ran out of time, and `final_state` is the agent's
        /// state then.
        #[serde(default)]
        timed_out: bool,
        /// For a submitted message sent with `wait`: the state the agent's
        /// turn ended in, or its state when the wait timed out. `None` when
        /// nothing was waited on.
        #[serde(default)]
        final_state: Option<AgentState>,
        /// The `req` of the send this answers, when it carried one.
        #[serde(default)]
        req: Option<u64>,
    },
    /// The answer to a [`ClientMessage::MsgRead`]: the listed messages,
    /// oldest first.
    MsgList {
        pane: PaneId,
        messages: Vec<Message>,
        #[serde(default)]
        timed_out: bool,
        /// Whether this read marks what it lists Read. Only a pane reading
        /// its own mailbox without `peek` does, and only the server knows
        /// which pane the caller is.
        #[serde(default)]
        marked: bool,
    },
    /// The answer to a [`ClientMessage::MsgAck`]: how many messages it marked.
    MsgAcked { pane: PaneId, count: usize },
    /// The answer to a [`ClientMessage::AgentName`]: the pane's name now,
    /// and the session it is in, which the CLI prints beside it.
    AgentNamed {
        pane: PaneId,
        name: Option<String>,
        #[serde(default)]
        session: Option<String>,
    },
    /// The answer to a [`ClientMessage::AgentStatus`], sorted by pane id.
    AgentStatusList {
        panes: Vec<PaneStatusEntry>,
        /// The request's `req`, echoed.
        #[serde(default)]
        req: Option<u64>,
    },
    /// The answer to a [`ClientMessage::AgentWait`]: the agent's state, which
    /// is the one waited for unless `timed_out`.
    AgentWaited {
        target: Resolved,
        state: Option<AgentState>,
        #[serde(default)]
        timed_out: bool,
        /// The request's `req`, echoed.
        #[serde(default)]
        req: Option<u64>,
    },
    /// The answer to a [`ClientMessage::Ping`].
    Pong { nonce: u64 },
    /// The answer to a [`ClientMessage::AgentSession`]: the pane the report
    /// was attributed to and what became of it.
    AgentSessionStored {
        pane: PaneId,
        outcome: AgentSessionOutcome,
    },
    /// A message for a pane on the server that dialled this link, pushed to
    /// that link's connection alone: a reply going back the way the message
    /// it answers came. A request, not a stored [`Message`], since only the
    /// receiver can resolve `to`. Answered with
    /// [`ClientMessage::MsgInboundAck`] carrying the same `req`.
    MsgInbound {
        to: Target,
        body: String,
        deliver: Deliver,
        reply_to: Option<MsgRef>,
        origin: Origin,
        req: u64,
    },
    /// The answer to a [`ClientMessage::ListDirectory`].
    ///
    /// `path` is the requested path echoed back unchanged -- the panel matches
    /// on it to claim its own reply.
    ///
    /// `entries` and `error` are not exclusive in principle, but in practice a
    /// failed `read_dir` yields no entries. `error` is a HUMAN string shown in
    /// the panel rather than swallowed: "permission denied" is an ordinary
    /// answer for a directory, and an empty panel that might mean "empty" and
    /// might mean "denied" is the same ambiguity
    /// [`AgentList::detection_supported`](ServerMessage::AgentList) exists to
    /// remove.
    ///
    /// Entries arrive **unsorted-by-policy** in the server's chosen order
    /// (directories first, then by name) and **unfiltered**: hidden files are
    /// included, and the client hides them. That is what makes the `.` toggle
    /// instant instead of a round trip.
    DirectoryListing {
        path: String,
        #[serde(default)]
        entries: Vec<DirEntry>,
        #[serde(default)]
        error: Option<String>,
        /// Whether the listing hit the entry cap and is therefore INCOMPLETE.
        ///
        /// A directory with a hundred thousand files is real, and silently
        /// showing the first slice of one is a lie the user cannot detect. The
        /// panel says so on its own line.
        #[serde(default)]
        truncated: bool,
        /// **This server's** home directory, so the panel can render
        /// `~/Work/Remux` where the path is under it.
        ///
        /// It rides on the listing rather than being a client-side
        /// `$HOME` for the same reason the listing itself is not a client-side
        /// `read_dir`: the directory is on the SERVER, routinely a remote with a
        /// different username and, on macOS, a different layout entirely
        /// (`/Users/x`, not `/home/x`). Substituting the CLIENT's home would be
        /// the same failure one level down -- plausible, wrong on every remote,
        /// and worst where the two machines share a prefix, which renders `~`
        /// for a directory that is nobody's home there.
        ///
        /// Per-message rather than per-connection because that is what makes it
        /// impossible to pair with the wrong path: the panel substitutes only
        /// when the path it is holding is under the home that arrived WITH it.
        ///
        /// `None` from a server that predates the field, or one whose home
        /// cannot be resolved at all; the panel then shows the full path, which
        /// is the behaviour it had before this existed. That graceful `None` is
        /// what keeps the addition off [`PROTOCOL_VERSION`].
        ///
        /// Sent with its symlinks resolved, because the paths it is matched
        /// against come from a pane's cwd and are physical. A home under a
        /// symlink (Silverblue's `/home` -> `/var/home`) sent as `$HOME` spells
        /// it would never prefix them. An older server sends `$HOME` verbatim,
        /// which only loses the `~` on such a machine. A path that did not come
        /// from a cwd, such as one a user typed, has to be resolved the same way
        /// before it is matched against this.
        #[serde(default)]
        home: Option<String>,
    },
    /// Answer to [`ClientMessage::ListLayouts`]: the layout names
    /// [`RemuxCommand::LayoutSet`] accepts for the requester's active tab, in
    /// cycle order, and the name of the tab's layout now.
    ///
    /// `layouts` holds the automatic layouts `[layouts]` enables, then
    /// `"custom"` when the tab is Custom or has a restorable Custom layout.
    /// Both are empty when the requester has no session or no active tab.
    ///
    /// `request` is the id the [`ClientMessage::ListLayouts`] carried.
    ///
    /// It also answers [`ClientMessage::ListViewLayouts`], for a View: then
    /// `layouts` are the names [`ClientMessage::ViewSetLayout`] accepts, never
    /// `custom`, `current` is the View's layout, and `popup_open` is false.
    ///
    /// `layouts` is also empty while the active tab's popup is open, and
    /// `popup_open` says so. The server ignores `LayoutSet` then, because
    /// the popup is the input target and a layout switch would act on it.
    LayoutList {
        #[serde(default)]
        request: u64,
        layouts: Vec<String>,
        current: String,
        #[serde(default)]
        popup_open: bool,
    },
    /// The plan limits of each agent provider, pushed to every client
    /// subscribed with [`ClientMessage::SubscribeQuota`]. A full list each time.
    QuotaReport { providers: Vec<ProviderQuota> },
    /// The panes running an AI coding agent, pushed to every client subscribed
    /// with [`ClientMessage::SubscribeAgents`].
    ///
    /// A full list each time, not a diff: it is a handful of entries at most,
    /// and a diff would need the client to hold a baseline that a dropped push
    /// could desynchronize.
    AgentList {
        #[serde(default)]
        agents: Vec<AgentEntry>,
        /// Whether this server can detect agents AT ALL.
        ///
        /// Detection reads the PTY's foreground process group and then asks the
        /// OS to name that process -- `/proc/<pid>/comm` on Linux, `sysinfo` on
        /// macOS. Both work; a server on anything else falls back to `"shell"`
        /// for every pid and so can never match a configured agent command.
        /// Without this the panel would render an empty list there --
        /// indistinguishable from "you have no agents running", and exactly the
        /// sort of thing that gets reported as a bug. The panel says so instead.
        ///
        /// It belongs on the wire rather than being a `cfg!` in the client:
        /// a macOS client attached to a Linux server detects fine, and it is
        /// the SERVER's platform that decides. Defaults to `true`, so a peer
        /// that omits it is assumed capable.
        ///
        /// **It is COMPILE-TIME, and so answers "could this build ever
        /// detect?", not "did detection work?"** A Linux server with no `/proc`
        /// mounted, or one configured `commands = []` (which makes the sampler
        /// return early before it looks at a single pane), both report `true`
        /// beside an empty list -- the exact ambiguity this field exists to
        /// remove, surviving in the cases it cannot see. Narrowing it would mean
        /// reporting a REASON rather than a capability; worth doing if either
        /// case turns out to bite, and deliberately not guessed at now.
        #[serde(default = "default_true")]
        detection_supported: bool,
    },
    /// Response to a `ListSessionTree` request with the full hierarchy.
    SessionTree {
        folders: Vec<FolderTreeEntry>,
        unfiled: Vec<SessionTreeEntry>,
        /// Names of dormant (saved-but-not-live) sessions that can be
        /// resurrected. Empty unless the server runs with `save_sessions` and
        /// `automatic_restore = false`. `#[serde(default)]` keeps the field
        /// optional on the wire for back-compat with older peers.
        #[serde(default)]
        dormant: Vec<String>,
        /// Every pane id in the dormant sessions' layout trees. A client
        /// verifying a restored View cell on this server tells a dormant pane
        /// from a gone one with it. Empty from a server built before views
        /// were restored, so a cell on one of its dormant panes reads as gone.
        #[serde(default)]
        dormant_panes: Vec<u64>,
        /// This server's `state_id`. `None` from a server built before views
        /// were restored, and then a restored cell is checked by pane id alone.
        #[serde(default)]
        state_id: Option<String>,
    },
    /// A full snapshot of one pane's rendered screen, pushed to every client
    /// subscribed to `pane_id`. Independent of the client's foreground
    /// session/tab. Full snapshot each change for now (no diffing).
    PaneContent {
        pane_id: PaneId,
        cols: u16,
        rows: u16,
        cells: Vec<Vec<RenderCell>>,
        /// Source pane's cursor position (already clamped to `cols`/`rows`) and
        /// visibility, so a focused View cell can render the real cursor.
        #[serde(default)]
        cursor_x: u16,
        #[serde(default)]
        cursor_y: u16,
        #[serde(default)]
        cursor_visible: bool,
        /// The source pane's DECCKM (application cursor keys) state, so a focused
        /// cell encodes arrows/nav for THAT pane, not the foreground session's.
        #[serde(default)]
        application_cursor_keys: bool,
        /// The source pane's bracketed-paste (2004) state, so a paste into a
        /// focused cell is wrapped for THAT pane, not the foreground session's.
        /// Defaults `true` for the same reason as on the render messages: an
        /// older server that omits it must keep behaving as it does today.
        #[serde(default = "default_true")]
        bracketed_paste: bool,
        /// The pane's session and tab names, for the cell's border title
        /// (`session / tab`, host-prefixed for remotes by the client). Kept live
        /// so a rename updates the label. `#[serde(default)]` keeps the message
        /// decodable from an older peer that omits them.
        #[serde(default)]
        session_name: String,
        #[serde(default)]
        tab_name: String,
        /// Whether the source pane is currently "session-visible" -- shown in the
        /// active tab of at least one attached client, so its real session drives
        /// it at full size. A View cell whose pane is session-visible renders an
        /// "Active in session" placeholder instead of the (full-size) streamed
        /// content and imposes no size demand. `#[serde(default)]` (false) keeps
        /// the message decodable from an older peer that omits it -- the safe
        /// direction (treat as not-visible = stream content as before).
        #[serde(default)]
        session_visible: bool,
        /// What the cell's label is rendered from. `None` from an older server,
        /// whose cells keep the `session / tab` label.
        #[serde(default)]
        pane_name: Option<PaneNameInfo>,
    },
    /// Direct acknowledgement to the client that issued a `ViewCreate`, carrying
    /// the id the new view was assigned. Sent alongside the `ViewList` broadcast
    /// so the creator can immediately refer to the view it just made.
    ViewCreated { id: ViewId },
    /// The full current state of every shared view. Broadcast to ALL connected
    /// clients after any view mutation, and pushed once to a client when it
    /// connects, so every terminal stays in sync with the shared registry.
    ViewList {
        #[serde(default)]
        views: Vec<ViewInfo>,
    },
    /// Whether this client's mirror pin is set. Answers every
    /// [`ClientMessage::SetMirror`] with that request's `seq`, and is also
    /// pushed unasked when the server ends a pin itself, stamped with the
    /// `seq` of the last `SetMirror` it handled from this client.
    MirrorState { on: bool, seq: u64 },
}

// ---------------------------------------------------------------------------
// Shared view snapshot (server -> client)
// ---------------------------------------------------------------------------

/// One cell of a shared view: a reference to a real pane on a specific
/// connection.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CellInfo {
    /// Stable, per-view identity for this cell.
    pub id: CellId,
    /// Which connection (from the client's perspective) hosts the pane.
    pub conn: ConnDescriptor,
    /// The aliased pane's id on that connection.
    pub pane_id: PaneId,
    /// Why the cell cannot be streamed yet. A client never subscribes a
    /// pending cell and never sends it input. `None` from a server built before
    /// views were restored, which never has one.
    #[serde(default)]
    pub pending: Option<CellPending>,
    /// The remote's `state_id` when the cell was added, `None` for a Local
    /// cell or one added without it. A verifying client drops the cell when
    /// the remote now reports a different id.
    #[serde(default)]
    pub origin: Option<String>,
}

/// Why a restored view cell is not streamed yet. Set only by a restore, and
/// never persisted, so every restore sets it again.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CellPending {
    /// A remote cell that no client has checked against the remote yet.
    Unverified,
    /// The cell's pane is in a dormant session. A `SubscribePane` for it would
    /// answer `PaneExited`, and the client treats that as final.
    Dormant,
}

/// A snapshot of one shared view's state, as carried in [`ServerMessage::ViewList`].
///
/// Fields marked `#[serde(default)]` may grow in later protocol revisions
/// without breaking older peers.
///
/// Not `PartialEq`: the embedded [`LayoutMode`]/[`LayoutNode`] are not `PartialEq`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ViewInfo {
    pub id: ViewId,
    pub name: String,
    #[serde(default)]
    pub cells: Vec<CellInfo>,
    /// The view's automatic layout mode. The full [`LayoutMode`] travels so a
    /// (Phase 2) client can composite the cells without an extra round trip.
    #[serde(default)]
    pub layout: crate::server::layout::LayoutMode,
    /// The persistent manual arrangement, once the user has resized/moved a
    /// cell. `None` means the automatic `layout` is in effect; `Some` means the
    /// view reports its layout name as `custom`.
    #[serde(default)]
    pub custom_tree: Option<crate::server::layout::LayoutNode>,
    /// Index of the focused cell within `cells`.
    #[serde(default)]
    pub focused: usize,
    /// Whether the focused cell is zoomed.
    #[serde(default)]
    pub zoomed: bool,
    /// How the zoom is shown while `zoomed` is set, and the configured
    /// `[zoom] mode` while it is not.
    #[serde(default)]
    pub zoom_mode: crate::config::ZoomMode,
    /// The server's `(width_pct, height_pct)` for a float. It travels here
    /// because `[zoom]` is server config and each terminal computes the box from
    /// its own size.
    #[serde(default = "default_float_pct")]
    pub float_pct: (u8, u8),
}

fn default_float_pct() -> (u8, u8) {
    crate::config::ZoomConfig::default().float_pct()
}

// ---------------------------------------------------------------------------
// Agents
// ---------------------------------------------------------------------------

/// What an agent pane is doing, as the server classifies it.
///
/// Three states, deliberately, and honestly: `Background`, `Error` and progress
/// reporting need lifecycle hooks the agents do not give us yet, and five states
/// that misreport are worse than three that do not.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum AgentState {
    /// The agent is showing a visible approval, question or permission prompt
    /// and is blocked on the user.
    ///
    /// **Outranks [`AgentState::Working`]**, and never decays on silence -- a
    /// blocked agent produces no output PRECISELY BECAUSE it is waiting, so a
    /// state that decayed would vanish at the moment the user most needs it.
    NeedsInput,
    /// Output reached this pane within the working window.
    Working,
    /// Neither of the above.
    Idle,
}

fn default_true() -> bool {
    true
}

/// One pane running an AI coding agent.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentEntry {
    pub pane_id: PaneId,
    /// The session the pane lives in, for the panel's label and its jump.
    pub session: String,
    /// The index of the tab within that session.
    pub tab_index: usize,
    /// The detected foreground command, e.g. `"claude"`. One of the configured
    /// agent commands by construction: a pane running anything else is not an
    /// entry at all.
    pub command: String,
    pub state: AgentState,
    /// The pane's settled window title (`OSC 0` / `OSC 2`), if it has one.
    #[serde(default)]
    pub title: Option<String>,
    /// The name the user gave the pane, which outranks every other name.
    #[serde(default)]
    pub custom_name: Option<String>,
    /// The basename of the pane's working directory, for a `{cwd}` in the
    /// client's `pane_title` template.
    #[serde(default)]
    pub cwd: Option<String>,
    /// The pane's messaging name: the address other panes send to.
    #[serde(default)]
    pub name: Option<String>,
    /// How many messages in the pane's mailbox are unread.
    #[serde(default)]
    pub unread: usize,
    /// Whether some client attached to this server has the pane in front of it:
    /// the input target of a session at least one client is attached to. A
    /// client's desktop notifications skip such a pane, because a person is
    /// already looking at it.
    ///
    /// Any client, not only the recipient, because a notification for an agent
    /// the user is watching on another terminal is noise. No `PROTOCOL_VERSION`
    /// bump: an older server omits the field, which decodes as `false`, and the
    /// client then falls back to its own knowledge of where the user is.
    #[serde(default)]
    pub focused: bool,
}

/// One provider's plan limits, as its own CLI reported them.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProviderQuota {
    /// The provider's display name, e.g. `Claude`.
    pub name: String,
    pub plan: Option<String>,
    pub state: QuotaState,
    /// Kept from the last good answer when `state` is `Failed`.
    pub windows: Vec<QuotaWindow>,
    /// How old `windows` is.
    pub age_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum QuotaState {
    /// No run has finished yet.
    Loading,
    Ready,
    /// The program, or the provider's config directory, does not exist.
    NotInstalled,
    /// The CLI answered that there is no plan login. Claude gives the same
    /// answer for an API key.
    SignedOut,
    Failed(QuotaError),
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum QuotaError {
    Timeout,
    /// The CLI ended, or could not be started, before it answered.
    Exited,
    /// The CLI answered something this build cannot read.
    Unreadable,
}

/// The most windows of one provider that are kept.
pub const MAX_QUOTA_WINDOWS: usize = 16;

/// The longest plan, label or provider name, in characters.
const MAX_QUOTA_TEXT: usize = 24;

/// A vendor's text, safe to show: bounded, without control characters or
/// characters that change how the text around them is shown, and `None` when
/// nothing is left. Used where a reply is read and again where a report
/// arrives, because the other end may not have cleaned it.
pub fn clean_quota_text(text: &str) -> Option<String> {
    let text: String = text
        .chars()
        .filter(|&c| !c.is_control() && !is_invisible(c))
        .take(MAX_QUOTA_TEXT)
        .collect();
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

/// One rate-limit window.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct QuotaWindow {
    pub label: String,
    /// 0 to 100. 100 only when the limit is reached: 99.6 is sent as 99.
    pub used_percent: u8,
    /// Time REMAINING, not a timestamp, because the two machines' clocks can
    /// differ.
    pub resets_in_ms: Option<u64>,
}

/// A message's id: minted by one server, monotonic, never reused.
pub type MsgId = u64;

/// What an [`Address`] names on its server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Target {
    Name(String),
    Pane(PaneId),
}

/// `[<host>:](<name> | %<pane_id>)`. `%` is the pane sigil because it is inert
/// in every shell.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Address {
    pub host: Option<String>,
    pub target: Target,
}

impl std::str::FromStr for Address {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (host, rest) = match s.split_once(':') {
            Some((host, rest)) => (Some(host), rest),
            None => (None, s),
        };
        if let Some(host) = host {
            if !valid_host(host) {
                return Err(format!("bad host in address {s:?}"));
            }
        }
        let target = match rest.strip_prefix('%') {
            Some(digits) if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) => {
                Target::Pane(
                    digits
                        .parse()
                        .map_err(|_| format!("pane id out of range in {s:?}"))?,
                )
            }
            Some(_) => return Err(format!("bad pane id in address {s:?}")),
            None if valid_name(rest) => Target::Name(rest.to_string()),
            None => return Err(format!("bad name in address {s:?}")),
        };
        Ok(Address {
            host: host.map(str::to_string),
            target,
        })
    }
}

impl std::fmt::Display for Address {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(host) = &self.host {
            write!(f, "{host}:")?;
        }
        match &self.target {
            Target::Name(name) => f.write_str(name),
            Target::Pane(id) => write!(f, "%{id}"),
        }
    }
}

/// A remote's name as an address spells it: `[A-Za-z0-9._-]+`, not starting
/// with `.` or `-`, so it cannot read as an option where it is printed into a
/// command line. Checked on the server too, because the wire carries any string
/// and a host is written to the log.
///
/// A host any of whose `-`/`_` parts is a reserved word is refused as a name
/// is (see [`reserved_part`]): `from user:alpha` would read as a message from
/// the user. Compared without case, because a host keeps its capitals.
pub fn valid_host(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with('.')
        && !s.starts_with('-')
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        && reserved_part(&s.to_ascii_lowercase()).is_none()
}

/// A character that is not shown itself but can change how the text around
/// it is shown: Unicode's Default_Ignorable_Code_Point (DerivedCoreProperties
/// 17.0.0, which covers bidirectional controls, zero-width characters,
/// variation selectors, fillers and tag characters), plus the line and
/// paragraph separators, the interlinear annotation characters, and the
/// format characters (Cf) that property leaves out: the prepended
/// concatenation marks and the Egyptian hieroglyph format controls. With
/// those, every assigned Cf character in Unicode 17.0 is in the set.
/// Unassigned code points outside the listed ranges are not, because that
/// would take the whole character table. Text holding one can display as
/// text it does not contain, and a tag character is read by a model while a
/// person sees nothing.
///
/// Whether one is allowed where it stands is [`hidden_chars`]'s question.
pub fn is_invisible(c: char) -> bool {
    matches!(
        c,
        '\u{00AD}'
            | '\u{034F}'
            | '\u{0600}'..='\u{0605}'
            | '\u{061C}'
            | '\u{06DD}'
            | '\u{070F}'
            | '\u{0890}'..='\u{0891}'
            | '\u{08E2}'
            | '\u{115F}'..='\u{1160}'
            | '\u{17B4}'..='\u{17B5}'
            | '\u{180B}'..='\u{180F}'
            | '\u{200B}'..='\u{200F}'
            | '\u{2028}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}'
            | '\u{3164}'
            | '\u{FE00}'..='\u{FE0F}'
            | '\u{FEFF}'
            | '\u{FFA0}'
            | '\u{FFF0}'..='\u{FFFB}'
            | '\u{110BD}'
            | '\u{110CD}'
            | '\u{13430}'..='\u{1343F}'
            | '\u{1BCA0}'..='\u{1BCA3}'
            | '\u{1D173}'..='\u{1D17A}'
            | '\u{E0000}'..='\u{E0FFF}'
    )
}

/// A character a joiner or a variation selector can attach to: one that is
/// there, is not a control character and is not [`is_invisible`].
fn is_base(c: Option<char>) -> bool {
    c.is_some_and(|c| !c.is_control() && !is_invisible(c))
}

/// A [`is_base`] character outside ASCII. Joiners and variation selectors
/// attach only to these, so plain ASCII text admits no invisible character
/// at all.
fn is_wide_base(c: Option<char>) -> bool {
    is_base(c) && c.is_some_and(|c| !c.is_ascii())
}

/// Whether the invisible character at `at` is allowed among its neighbours.
/// Emoji, Persian and Indic text and hyphenation need a few of them, so
/// those are allowed one at a time and only where the text they belong to
/// needs them:
///
/// - a zero width joiner or non-joiner between two non-ASCII base
///   characters;
/// - a soft hyphen between two non-ASCII letters;
/// - a text or emoji variation selector after a non-ASCII base character
///   that is not a letter (emoji are symbols), or U+FE0F in a keycap (`#`,
///   `*` or a digit, U+FE0F, U+20E3);
/// - a variation selector then a zero width joiner, between two non-ASCII
///   base characters, because the emoji sequences for the rainbow flag or
///   the heart on fire need it.
///
/// So plain ASCII text hides nothing. Between two non-ASCII characters at
/// most 3 bits can hide: a ZWJ or ZWNJ, alone or after a selector. Combining
/// marks, private-use and unassigned code points count as base characters,
/// so they can anchor a chain of such characters, but each one takes a
/// visible cell.
fn allowed_invisible(chars: &[char], at: usize) -> bool {
    let near = |offset: isize| {
        at.checked_add_signed(offset)
            .and_then(|i| chars.get(i).copied())
    };
    let selector = |c: Option<char>| matches!(c, Some('\u{FE0E}' | '\u{FE0F}'));
    let letter = |c: Option<char>| is_wide_base(c) && c.is_some_and(char::is_alphabetic);
    let symbol = |c: Option<char>| is_wide_base(c) && !c.is_some_and(char::is_alphabetic);
    match chars[at] {
        '\u{200D}' => {
            is_wide_base(near(1))
                && (is_wide_base(near(-1)) || (selector(near(-1)) && is_wide_base(near(-2))))
        }
        '\u{200C}' => is_wide_base(near(-1)) && is_wide_base(near(1)),
        '\u{00AD}' => letter(near(-1)) && letter(near(1)),
        '\u{FE0F}'
            if matches!(near(-1), Some('0'..='9' | '#' | '*')) && near(1) == Some('\u{20E3}') =>
        {
            true
        }
        '\u{FE0E}' | '\u{FE0F}' => {
            symbol(near(-1))
                && (!near(1).is_some_and(is_invisible)
                    || (near(1) == Some('\u{200D}') && is_wide_base(near(2))))
        }
        _ => false,
    }
}

/// The byte offset of every [`is_invisible`] character in `s` that is not
/// allowed where it stands. The server refuses a body or label holding one,
/// and the CLI shows each one as an escape. Both walk the whole string, so
/// they judge each character by the same neighbours.
pub fn hidden_chars(s: &str) -> impl Iterator<Item = (usize, char)> + '_ {
    let chars: Vec<char> = s.chars().collect();
    s.char_indices()
        .enumerate()
        .filter(move |&(i, (_, c))| is_invisible(c) && !allowed_invisible(&chars, i))
        .map(|(_, found)| found)
}

/// Words no pane's name may be, or contain as a part. Mail is rendered
/// `from <name> (<session>), #N:`, and a pane named `user`, or `claude-user`,
/// would forge the one sender a model trusts most. A part is what `-` and `_`
/// separate, so `user1` and `users` are names and `my-user` is not.
///
/// `remux` is not among them: it names the tool, not a party a model trusts
/// over another agent, and an unnamed agent is auto-named after its session,
/// which for many users is `Remux`.
pub const RESERVED_NAMES: [&str; 8] = [
    "user",
    "system",
    "claude",
    "human",
    "assistant",
    "anthropic",
    "operator",
    "developer",
];

/// The first part of `s` that is a reserved word, if any.
pub fn reserved_part(s: &str) -> Option<&str> {
    s.split(['-', '_'])
        .find(|part| RESERVED_NAMES.contains(part))
}

/// An agent name: `[a-z][a-z0-9_-]{0,31}`, and not one of [`RESERVED_NAMES`].
/// A grammar rather than free text, because a name is an address and must
/// survive a shell unquoted.
pub fn valid_name(s: &str) -> bool {
    let mut bytes = s.bytes();
    bytes.next().is_some_and(|b| b.is_ascii_lowercase())
        && s.len() <= 32
        && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
        && reserved_part(s).is_none()
}

/// Why `s` is not a name, for a refusal: a reserved word, or not the grammar.
pub fn bad_name_reason(s: &str) -> String {
    match reserved_part(s) {
        Some(word) => format!(
            "\"{word}\" is reserved: {} cannot be names or parts of names",
            RESERVED_NAMES.join(", ")
        ),
        None => "use [a-z][a-z0-9_-]{0,31}".to_string(),
    }
}

/// The message a reply answers. `host` is `None` for this server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MsgRef {
    pub host: Option<String>,
    pub id: MsgId,
}

/// `Submitted` is not `Read`: a submitted message was typed into the pane, and
/// whether the agent processed it is unknown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MsgState {
    Queued,
    Submitted,
    Read,
}

/// Who sent a message, as the SERVER established it. Never client-supplied.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Sender {
    /// A pane on this server, verified from the connecting process.
    Pane {
        pane_id: PaneId,
        name: Option<String>,
        session: String,
    },
    /// A pane on another server, as that server asserted it over a peer link.
    Remote {
        host: String,
        pane_id: PaneId,
        name: Option<String>,
        /// The sender's session on its own server, from the link's
        /// `Origin`. Empty in a message stored, or listed by a server,
        /// before the session was kept.
        #[serde(default)]
        session: String,
    },
}

impl ClientMessage {
    /// Name this request `req`, for a link carrying many to match each
    /// answer to its request. A message that is no request keeps no `req`.
    pub fn set_req(&mut self, req: u64) {
        if let ClientMessage::MsgSend { req: slot, .. }
        | ClientMessage::AgentStatus { req: slot, .. }
        | ClientMessage::AgentWait { req: slot, .. } = self
        {
            *slot = Some(req);
        }
    }
}

impl ServerMessage {
    /// An [`ServerMessage::Error`] with a machine-readable `code`.
    pub fn refused(code: &str, message: impl Into<String>) -> Self {
        ServerMessage::Error {
            message: message.into(),
            code: Some(code.to_string()),
            req: None,
        }
    }

    /// This answer to the request `req` named, echoing it so a link carrying
    /// many requests can match the answer to its request. `None` leaves the
    /// answer as it is, which is every answer to a local client.
    pub fn with_req(mut self, req: Option<u64>) -> Self {
        if let Some(req) = req {
            if let ServerMessage::MsgSent { req: slot, .. }
            | ServerMessage::Error { req: slot, .. }
            | ServerMessage::AgentStatusList { req: slot, .. }
            | ServerMessage::AgentWaited { req: slot, .. } = &mut self
            {
                *slot = Some(req);
            }
        }
        self
    }

    /// The `req` an answer echoes, for a link matching it to its request.
    pub fn req(&self) -> Option<u64> {
        match self {
            ServerMessage::MsgSent { req, .. }
            | ServerMessage::Error { req, .. }
            | ServerMessage::AgentStatusList { req, .. }
            | ServerMessage::AgentWaited { req, .. } => *req,
            _ => None,
        }
    }

    /// The variant's name, for a log line or an error about a reply nobody
    /// expected. Never the contents: a reply can carry message bodies,
    /// clipboard data and screen text.
    pub fn variant_name(&self) -> &'static str {
        match self {
            ServerMessage::FullRender { .. } => "FullRender",
            ServerMessage::RenderDiff { .. } => "RenderDiff",
            ServerMessage::ScrollRender { .. } => "ScrollRender",
            ServerMessage::SessionList { .. } => "SessionList",
            ServerMessage::Error { .. } => "Error",
            ServerMessage::Event(..) => "Event",
            ServerMessage::CopyToClipboard { .. } => "CopyToClipboard",
            ServerMessage::ScrollbackContent { .. } => "ScrollbackContent",
            ServerMessage::ScrollbackInfo { .. } => "ScrollbackInfo",
            ServerMessage::SessionBorderStyle { .. } => "SessionBorderStyle",
            ServerMessage::CliSpawned { .. } => "CliSpawned",
            ServerMessage::MsgSent { .. } => "MsgSent",
            ServerMessage::MsgList { .. } => "MsgList",
            ServerMessage::MsgAcked { .. } => "MsgAcked",
            ServerMessage::AgentNamed { .. } => "AgentNamed",
            ServerMessage::AgentStatusList { .. } => "AgentStatusList",
            ServerMessage::AgentWaited { .. } => "AgentWaited",
            ServerMessage::Pong { .. } => "Pong",
            ServerMessage::AgentSessionStored { .. } => "AgentSessionStored",
            ServerMessage::MsgInbound { .. } => "MsgInbound",
            ServerMessage::DirectoryListing { .. } => "DirectoryListing",
            ServerMessage::AgentList { .. } => "AgentList",
            ServerMessage::QuotaReport { .. } => "QuotaReport",
            ServerMessage::SessionTree { .. } => "SessionTree",
            ServerMessage::PaneContent { .. } => "PaneContent",
            ServerMessage::ViewCreated { .. } => "ViewCreated",
            ServerMessage::ViewList { .. } => "ViewList",
            ServerMessage::ContextMenu { .. } => "ContextMenu",
            ServerMessage::PaneRightUnclaimed { .. } => "PaneRightUnclaimed",
            ServerMessage::LayoutList { .. } => "LayoutList",
            ServerMessage::MirrorState { .. } => "MirrorState",
        }
    }

    /// Whether the server sends this unasked to a connection that never
    /// subscribed to anything: a broadcast or a frame. A one-shot request
    /// skips these while it waits for its answer, because any connection can
    /// receive a broadcast such as `Event(SessionCreated)` at any moment.
    ///
    /// The subscription messages are not treated alike. `AgentList` is only
    /// ever pushed, so it counts as a push. `SessionTree` also answers
    /// `ListSessionTree`, so it counts as an answer, which is wrong for a
    /// connection that sent `SubscribeSessionTree`. A verb that subscribes
    /// must revisit this.
    pub fn is_push(&self) -> bool {
        match self {
            ServerMessage::FullRender { .. }
            | ServerMessage::RenderDiff { .. }
            | ServerMessage::ScrollRender { .. }
            | ServerMessage::Event(..)
            | ServerMessage::CopyToClipboard { .. }
            | ServerMessage::SessionBorderStyle { .. }
            | ServerMessage::AgentList { .. }
            | ServerMessage::QuotaReport { .. }
            | ServerMessage::PaneContent { .. }
            | ServerMessage::ViewList { .. }
            | ServerMessage::MirrorState { .. }
            | ServerMessage::MsgInbound { .. } => true,
            ServerMessage::SessionList { .. }
            | ServerMessage::Error { .. }
            | ServerMessage::ScrollbackContent { .. }
            | ServerMessage::ScrollbackInfo { .. }
            | ServerMessage::CliSpawned { .. }
            | ServerMessage::MsgSent { .. }
            | ServerMessage::MsgList { .. }
            | ServerMessage::MsgAcked { .. }
            | ServerMessage::AgentNamed { .. }
            | ServerMessage::AgentStatusList { .. }
            | ServerMessage::AgentWaited { .. }
            | ServerMessage::Pong { .. }
            | ServerMessage::AgentSessionStored { .. }
            | ServerMessage::DirectoryListing { .. }
            | ServerMessage::ContextMenu { .. }
            | ServerMessage::PaneRightUnclaimed { .. }
            | ServerMessage::LayoutList { .. }
            | ServerMessage::SessionTree { .. }
            | ServerMessage::ViewCreated { .. } => false,
        }
    }
}

/// Which session an agent is running: an id, or the path of its session
/// file for an agent that names sessions by file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AgentSessionRef {
    Id(String),
    Path(String),
}

/// The kind of an [`AgentSessionRef`], without its value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RefKind {
    Id,
    Path,
}

impl RefKind {
    pub fn as_str(self) -> &'static str {
        match self {
            RefKind::Id => "id",
            RefKind::Path => "path",
        }
    }
}

impl AgentSessionRef {
    pub fn kind(&self) -> RefKind {
        match self {
            AgentSessionRef::Id(_) => RefKind::Id,
            AgentSessionRef::Path(_) => RefKind::Path,
        }
    }

    pub fn value(&self) -> &str {
        match self {
            AgentSessionRef::Id(v) | AgentSessionRef::Path(v) => v,
        }
    }
}

/// What a [`ClientMessage::AgentSession`] did to the pane's record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AgentSessionOutcome {
    Stored,
    Replaced,
    Unchanged,
}

/// How the sender wants a message delivered. Every message is stored in the
/// mailbox whatever this says; `Submit` and `Auto` also ask for it to be typed
/// into the pane, which a later release adds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Deliver {
    Mailbox,
    Submit,
    Auto,
}

/// How a message was actually delivered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Delivery {
    Mailbox,
    Submitted,
    Forwarded,
}

/// One pane as `remux agent ls` and `remux agent status` show it. Its own
/// type rather than [`AgentEntry`], whose `command` is a configured agent by
/// construction: a named shell pane, or one holding mail, belongs here too,
/// with `command` and `state` both `None`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneStatusEntry {
    pub pane_id: PaneId,
    pub session: String,
    pub tab_index: usize,
    pub command: Option<String>,
    pub state: Option<AgentState>,
    pub name: Option<String>,
    /// Queued messages, not counting expired ones.
    pub unread: usize,
    /// The server the pane is on, as this one names it in `[remotes]`:
    /// `None` for a pane on the server that answered.
    #[serde(default)]
    pub host: Option<String>,
}

/// The pane an [`Address`] named, as the server resolved it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resolved {
    pub host: Option<String>,
    pub pane_id: PaneId,
    pub name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    pub id: MsgId,
    pub from: Sender,
    pub to: PaneId,
    pub body: String,
    /// Unix milliseconds on the server's clock.
    pub created_ms: u64,
    pub expires_ms: u64,
    pub state: MsgState,
    pub reply_to: Option<MsgRef>,
    /// For a message that came over a link: the forwarding server, as this
    /// server names that link, and its id for the message.
    #[serde(default)]
    pub origin: Option<MsgRef>,
}

/// What a client needs to name a pane with its own `[appearance] pane_title`
/// template. The client renders it rather than the server because only the
/// client knows the remote's name (`{host}`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PaneNameInfo {
    /// The name the user gave the pane, which outranks the template.
    #[serde(default)]
    pub custom: Option<String>,
    /// The settled window title, if it is still valid.
    #[serde(default)]
    pub title: Option<String>,
    /// The pane's foreground process name.
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub tab_index: usize,
    /// The basename of the pane's working directory.
    #[serde(default)]
    pub cwd: Option<String>,
}

/// One entry in a [`ServerMessage::DirectoryListing`].
///
/// A name, not a path: the directory it belongs to is the listing's `path`, and
/// repeating it on every row would put the same string on the wire a thousand
/// times.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DirEntry {
    pub name: String,
    /// Whether this entry can be DESCENDED INTO, following symlinks -- so a
    /// symlink pointing at a directory is `is_dir` AND `is_symlink`, and
    /// `Enter` on it descends, which is what a shell's `cd` does. A broken
    /// symlink is neither.
    pub is_dir: bool,
    pub is_symlink: bool,
    pub size: u64,
}

// ---------------------------------------------------------------------------
// Pane geometry (sent from server to client for scoped visual mode)
// ---------------------------------------------------------------------------

/// Rectangle describing a focused pane's position and size in the composited
/// screen buffer. Sent alongside render messages so the client can scope
/// visual-mode selection to the active pane.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PaneRect {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
    /// Where a `PaneFocus*` from this pane would move focus. The client needs
    /// it because the rect alone cannot say: in Monocle, or with the pane
    /// zoomed, the rect touches every edge while other panes still exist in
    /// each direction.
    ///
    /// The all-`false` default is what an older server decodes to, and it
    /// keeps that server's clients on the geometric edge test alone, which is
    /// how they behaved before the field existed. No `PROTOCOL_VERSION` bump:
    /// the field decodes both ways, the same reasoning
    /// `DirectoryListing::home` records for being added at 11.
    #[serde(default)]
    pub neighbors: FocusNeighbors,
}

/// For each direction, whether the server has a pane to focus that way.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct FocusNeighbors {
    pub left: bool,
    pub right: bool,
    pub up: bool,
    pub down: bool,
}

impl FocusNeighbors {
    pub fn toward(&self, dir: &FocusDirection) -> bool {
        match dir {
            FocusDirection::Left => self.left,
            FocusDirection::Right => self.right,
            FocusDirection::Up => self.up,
            FocusDirection::Down => self.down,
        }
    }
}

// ---------------------------------------------------------------------------
// Rendering primitives
// ---------------------------------------------------------------------------

/// Serde default for [`RenderCell::width`]. Older peers that omit the field
/// decode as normal (single-column) width.
fn default_cell_width() -> u8 {
    1
}

/// A single cell in the rendered terminal grid.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RenderCell {
    pub c: char,
    pub fg: CellColor,
    pub bg: CellColor,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    /// Display width in columns: `1` normal, `2` wide lead (CJK/emoji), `0`
    /// continuation cell placed after a wide lead. Defaults to `1` on the wire
    /// for back-compat with peers that predate the field.
    #[serde(default = "default_cell_width")]
    pub width: u8,
    /// Zero-width combining marks composed onto the base glyph `c`. Empty in the
    /// overwhelmingly common case; `skip_serializing_if` keeps empty cells at
    /// zero wire bytes so ASCII rendering is unchanged on the wire.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub combining: Vec<char>,
    /// OSC 8 hyperlink target URI for this cell, if any. Omitted on the wire in
    /// the common (non-linked) case; older peers that predate the field decode
    /// it as `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hyperlink: Option<String>,
}

impl Default for RenderCell {
    fn default() -> Self {
        Self {
            c: ' ',
            fg: CellColor::Default,
            bg: CellColor::Default,
            bold: false,
            italic: false,
            underline: false,
            width: 1,
            combining: Vec::new(),
            hyperlink: None,
        }
    }
}

/// The popup terminal's contents and cursor, interior-local.
///
/// While a client holds one, the frame's `focused_pane_rect` is `None` and its
/// `cursor_visible` is `false`, because this layer owns both. `cells` is set on
/// a full layer and `changes` on a diff against the layer the client already
/// holds; a client treats a set `cells` as a replacement.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PopupCells {
    /// The popup's pane. One popup per tab, so this tells a client which tab's
    /// popup the layer is, to keep the position a key opened it at.
    #[serde(default)]
    pub pane_id: PaneId,
    pub cols: u16,
    pub rows: u16,
    pub cursor_x: u16,
    pub cursor_y: u16,
    pub cursor_visible: bool,
    pub cursor_style: u8,
    #[serde(default)]
    pub cells: Option<Vec<Vec<RenderCell>>>,
    #[serde(default)]
    pub changes: Vec<CellChange>,
}

/// A single changed cell for diff-based rendering.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CellChange {
    pub x: u16,
    pub y: u16,
    pub cell: RenderCell,
}

/// Terminal cell color representation.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum CellColor {
    /// Use the terminal's default foreground/background.
    Default,
    /// Standard 256-color palette index.
    Indexed(u8),
    /// True-color RGB value.
    Rgb(u8, u8, u8),
}

// ---------------------------------------------------------------------------
// Session tree entries (for session manager)
// ---------------------------------------------------------------------------

/// A folder containing sessions in the session tree.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FolderTreeEntry {
    pub name: String,
    pub sessions: Vec<SessionTreeEntry>,
}

/// A session entry in the session tree.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionTreeEntry {
    pub name: String,
    pub tabs: Vec<TabTreeEntry>,
    pub client_count: usize,
    pub is_current: bool,
}

/// A tab entry in the session tree.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TabTreeEntry {
    pub id: u64,
    pub name: String,
    pub panes: Vec<PaneTreeEntry>,
    /// Whether this is its session's ACTIVE tab.
    ///
    /// Needed because [`PaneTreeEntry::is_focused`] is per-tab -- every tab
    /// marks its own focused pane -- so without this a consumer cannot tell
    /// which of them is *the* focused pane of the session. `#[serde(default)]`
    /// decodes an older peer's tree as "no active tab", which reads as "unknown"
    /// rather than lying about one.
    #[serde(default)]
    pub is_active: bool,
}

/// A pane entry in the session tree.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PaneTreeEntry {
    pub id: u64,
    pub name: String,
    pub is_focused: bool,
    /// The pane's current working directory, for the `files` sidebar plugin to
    /// follow.
    ///
    /// Filled ONLY for the focused pane of an active tab: resolving it is a
    /// `/proc` readlink per pane (`persistence::get_pane_cwd`), and no consumer
    /// wants the other panes' directories. `None` everywhere else, and for a
    /// pane whose cwd could not be read.
    #[serde(default)]
    pub cwd: Option<String>,
}

// ---------------------------------------------------------------------------
// Session metadata
// ---------------------------------------------------------------------------

/// Entry returned in a session list response.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionListEntry {
    pub name: String,
    pub folder: Option<String>,
    pub tab_count: usize,
    pub client_count: usize,
}

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

/// All commands that can be executed within Remux, either from keybindings or
/// the command line.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum RemuxCommand {
    // -- Tab commands -------------------------------------------------------
    TabNew,
    TabClose,
    TabRename(String),
    TabGoto(usize),
    TabNext,
    TabPrev,
    TabMove(usize),

    // -- Pane commands ------------------------------------------------------
    PaneNew,
    PaneClose,
    PaneSplitVertical,
    PaneSplitHorizontal,
    PaneFocusLeft,
    PaneFocusRight,
    PaneFocusUp,
    PaneFocusDown,
    PaneStackAdd,
    PaneStackNext,
    PaneStackPrev,
    PaneMoveLeft,
    PaneMoveRight,
    PaneMoveUp,
    PaneMoveDown,
    /// Move the focused pane into the stack of its neighbour in that
    /// direction, as that stack's active pane.
    PaneStackIntoLeft,
    PaneStackIntoRight,
    PaneStackIntoUp,
    PaneStackIntoDown,
    /// Take the focused pane out of its stack into its own slot, split off
    /// the stack's slot on that side.
    PaneUnstackLeft,
    PaneUnstackRight,
    PaneUnstackUp,
    PaneUnstackDown,
    /// Move the attached session's focused pane, PTY and all, into the tab
    /// with this id, or into a new tab when `tab_id` is `None`. By id rather
    /// than index so that a tab closed or reordered by another client makes the
    /// move fail instead of hitting a different tab.
    ///
    /// Tab ids are unique across the server, so the tab may be in any session.
    /// `session` names the session a new tab is created in (`None` means the
    /// attached one). With a `tab_id` it is a cross-check: the move is refused
    /// when the tab is not in that session, for the same stale-tree reason the
    /// id exists.
    PaneMoveToTabTarget {
        tab_id: Option<u64>,
        #[serde(default)]
        session: Option<String>,
    },
    /// Move a whole tab, with its panes, from session `from` to session `to` on
    /// this server. `from` is a cross-check: the move is refused when the tab
    /// is no longer there, because the client chose it from a tree that may be
    /// stale. The requester follows the tab only when it was looking at it.
    TabMoveToSession {
        tab_id: u64,
        from: String,
        to: String,
    },
    PaneRename(String),
    /// Zoom the focused pane the way `[zoom] mode` says, or release a zoom of
    /// either mode.
    PaneToggleZoom,
    /// Zoom the focused pane to fill the tab whatever `[zoom] mode` says, or
    /// release a zoom of either mode. Refused in Monocle, which already fills
    /// the tab.
    PaneToggleZoomFullscreen,
    /// Zoom the focused pane as a centred float over the layout whatever
    /// `[zoom] mode` says, or release a zoom of either mode.
    PaneToggleZoomFloat,
    /// Open the pane context menu for the focused pane, anchored at the top-left
    /// cell of its content. Refused in Visual and Search mode and while the
    /// tab's popup is visible.
    PaneMenu,
    /// Write `^L` to the pane that takes input and keep its scrollback. The
    /// `^L` goes to whatever runs in the pane's foreground, as a Ctrl+L typed
    /// in a plain terminal would, so a job reads it as input. This is not
    /// `SendKey Ctrl-l`: a client sends that as `Input`, and the server drops
    /// the scrollback when `Input` carries a `^L`.
    PaneClear,
    /// Blank the pane that takes input and drop its scrollback. When the shell
    /// is in the pane's foreground it is also sent `^L`, so that it redraws its
    /// prompt. A foreground job is sent nothing and keeps the cursor's row,
    /// moved to the top. See `Screen::clear_screen_and_history`, which also
    /// covers the alternate screen.
    PaneClearScrollback,
    /// Show/hide the active tab's popup terminal, drawn over the layout. One
    /// popup per tab, shared by every attached client; the pane is spawned
    /// lazily on the tab's first toggle and its shell keeps running while
    /// hidden.
    ///
    /// The placement is where, and how big, the CLIENT opens the popup (`None`:
    /// its configured `popup_position` and percentages). Placement is
    /// client-side, so a client forwards this with `None` and the server
    /// ignores the field.
    PopupToggle(Option<crate::config::PopupPlacement>),

    // -- Resize commands ----------------------------------------------------
    ResizeLeft(u16),
    ResizeRight(u16),
    ResizeUp(u16),
    ResizeDown(u16),

    // -- Session commands ---------------------------------------------------
    SessionNew {
        name: String,
        folder: Option<String>,
    },
    SessionDetach,
    SessionRename(String),
    SessionList,
    /// Toggle to the previously-attached session ("last session", like tmux's
    /// last-session). CLIENT-side: intercepted by the client and never
    /// forwarded to the server.
    SessionSwitchLast,

    // -- Folder commands ----------------------------------------------------
    FolderNew(String),
    FolderDelete(String),
    FolderList,
    FolderMoveSession {
        session: String,
        folder: Option<String>,
    },

    // -- Buffer commands ----------------------------------------------------
    BufferEditInEditor,

    // -- Layout commands ------------------------------------------------------
    ToggleStyle,
    LayoutNext,
    /// Switch the active tab to the named layout (`"bsp"`, `"master_left"`, ...,
    /// `"custom"`). The server refuses a layout that `[layouts]` disables, and
    /// `"custom"` when the tab has no restorable Custom layout.
    LayoutSet(String),
    SetMaster,

    // -- System / mode commands ---------------------------------------------
    SessionSave,
    EnterNormal,
    EnterCommandMode,
    EnterVisualMode,
    /// Send raw key bytes to the active pane's PTY (used for leader-leader normal mode).
    SendKey(Vec<u8>),
    /// Enter search mode (client-side mode transition).
    EnterSearchMode,
    /// Open the session manager (client-side mode transition).
    OpenSessionManager,
    /// Connect to a remote (client-side command). The argument is either an
    /// SSH destination (`user@host` or an `~/.ssh/config` Host alias) or the
    /// name of a remote already declared in `[remotes]`. Opens the session
    /// manager and makes the remote and its sessions visible.
    RemoteConnect(String),
    /// Disconnect a connected remote (client-side command). The argument is the
    /// remote's name as the roster shows it. The connection is closed and the
    /// remote's sessions leave the switcher and the session tree until the user
    /// reconnects it; nothing on the far server is stopped.
    RemoteDisconnect(String),
    /// Open folder selection popup to move current session (client-side only).
    SessionMoveToFolder,
    /// Switch to a specific tab in a specific session.
    SessionSwitchTab {
        session: String,
        tab_index: usize,
    },
    /// Switch to a specific pane in a specific session and tab.
    SessionSwitchPane {
        session: String,
        tab_index: usize,
        pane_id: u64,
        /// Hide the tab's visible popup and focus the pane, instead of landing
        /// on the popup. The popup's pane and shell are kept.
        #[serde(default)]
        hide_popup: bool,
    },
    /// Close a tab by index in a specific session.
    TabCloseByIndex {
        session: String,
        tab_index: usize,
    },

    // -- Explicit-target structural commands --------------------------------
    // These operate on an arbitrary (named/indexed) target rather than the
    // requesting client's attached session, so the session manager can edit
    // sessions/folders/tabs/panes it is not currently attached to. Like the
    // other explicit-target commands above (SessionSwitchTab, TabCloseByIndex)
    // they are internal protocol commands issued by the session-manager UI and
    // are deliberately absent from the action registry (`action_specs()`), so
    // no binding string can name them -- a binding cannot supply their
    // structural arguments.
    /// Rename session `old` to `new`. Fail-silently if `old` is missing or
    /// `new` already exists.
    SessionRenameByName {
        old: String,
        new: String,
    },
    /// Rename folder `old` to `new`. Fail-silently if `old` is missing or
    /// `new` already exists.
    FolderRename {
        old: String,
        new: String,
    },
    /// Create a new tab (with its default pane) in the named target session.
    TabNewInSession {
        session: String,
    },
    /// Set the name of a tab by index in the target session.
    TabRenameByIndex {
        session: String,
        tab_index: usize,
        name: String,
    },
    /// Add a pane to a tab (by index) in the target session.
    PaneNewInTab {
        session: String,
        tab_index: usize,
    },
    /// Close a pane by id in the target session.
    PaneCloseById {
        session: String,
        pane_id: u64,
    },
    /// Set the custom name of a pane by id in the target session.
    PaneRenameById {
        session: String,
        pane_id: u64,
        name: String,
    },
    /// Move a tab (by index) left/right by `delta` within the target session.
    TabMoveByIndex {
        session: String,
        tab_index: usize,
        delta: i32,
    },
    /// Run `command` on the pane `pane_id` of the requester's attached session:
    /// focus it first, so a command that acts on the focused pane acts on this
    /// one. A no-op when the pane is gone, so a menu opened on a pane that has
    /// since closed cannot act on whatever is focused now.
    OnPane {
        pane_id: PaneId,
        command: Box<RemuxCommand>,
    },
    /// [`RemuxCommand::OnPane`] for a tab, by its id. The tab becomes the active
    /// one before `command` runs.
    OnTab {
        tab_id: u64,
        command: Box<RemuxCommand>,
    },
    /// Close a tab of `session` by id, as [`RemuxCommand::TabCloseByIndex`] does
    /// by index. A no-op when the tab is gone.
    TabCloseById {
        session: String,
        tab_id: u64,
    },
    /// Rename a tab of `session` by id. A no-op when the tab is gone.
    TabRenameById {
        session: String,
        tab_id: u64,
        name: String,
    },
    /// Move the active tab `delta` places, stopping at either end.
    TabMoveBy(i32),
    /// Zoom the focused pane in the configured mode, and do nothing when the
    /// tab is already zoomed. Unlike [`RemuxCommand::PaneToggleZoom`] it never
    /// releases a zoom.
    PaneEnsureZoom,
}

impl RemuxCommand {
    /// Whether executing this command should first return the requesting
    /// client to the live tail of its attached session.
    ///
    /// `broadcast_full_render` skips a client whose FOCUSED pane is scrolled,
    /// and that exclusion is load-bearing: it is also the PTY-output path, so
    /// another pane's output must never yank a scrolled reader to the bottom.
    /// The consequence is that a command which reshapes the screen produces no
    /// frame at all for a scrolled client -- focus moves, the highlight does
    /// not, and the session reads as frozen. Snapping first is what makes such
    /// a command visible, and the filter itself must stay as it is.
    ///
    /// `attached_session` is the REQUESTER's own attached session, empty when
    /// it has none. The session manager's explicit-target commands name the
    /// session they act on, and that target is frequently not the requester's;
    /// comparing the two here rather than at the call site keeps the target out
    /// of a second `match` over the same variants, which could drift from this
    /// one.
    ///
    /// The `match` is exhaustive with no `_` arm on purpose: a command added
    /// later must be classified deliberately rather than inherit a default --
    /// and one carrying a target session has it in scope to compare.
    pub fn returns_to_live_tail(&self, attached_session: &str) -> bool {
        match self {
            // Geometry, focus or the visible tab changes -- the screen the user
            // is looking at is no longer the one the command acted on.
            RemuxCommand::TabNew
            | RemuxCommand::TabClose
            | RemuxCommand::TabMove(_)
            | RemuxCommand::PaneNew
            | RemuxCommand::PaneClose
            | RemuxCommand::PaneSplitVertical
            | RemuxCommand::PaneSplitHorizontal
            | RemuxCommand::PaneStackAdd
            | RemuxCommand::PaneMoveLeft
            | RemuxCommand::PaneMoveRight
            | RemuxCommand::PaneMoveUp
            | RemuxCommand::PaneMoveDown
            | RemuxCommand::PaneStackIntoLeft
            | RemuxCommand::PaneStackIntoRight
            | RemuxCommand::PaneStackIntoUp
            | RemuxCommand::PaneStackIntoDown
            | RemuxCommand::PaneUnstackLeft
            | RemuxCommand::PaneUnstackRight
            | RemuxCommand::PaneUnstackUp
            | RemuxCommand::PaneUnstackDown
            | RemuxCommand::PaneMoveToTabTarget { .. }
            | RemuxCommand::PaneToggleZoom
            | RemuxCommand::PaneToggleZoomFullscreen
            | RemuxCommand::PaneToggleZoomFloat
            | RemuxCommand::PaneClear
            | RemuxCommand::PaneClearScrollback
            | RemuxCommand::PopupToggle(_)
            | RemuxCommand::ResizeLeft(_)
            | RemuxCommand::ResizeRight(_)
            | RemuxCommand::ResizeUp(_)
            | RemuxCommand::ResizeDown(_)
            | RemuxCommand::LayoutNext
            | RemuxCommand::LayoutSet(_)
            | RemuxCommand::SetMaster
            // `SessionSwitch*` name a session too, but they ATTACH the
            // requester to it, so the screen they reshape is always the one it
            // is about to be looking at -- unconditional, not target-compared.
            | RemuxCommand::SessionSwitchTab { .. }
            | RemuxCommand::SessionSwitchPane { .. }
            | RemuxCommand::SessionSwitchLast => true,

            // The session manager's explicit-target commands. They reshape the
            // named session, which is usually NOT the requester's: closing a tab
            // in someone else's session moves nothing on this client's screen,
            // so snapping it would cost the user their place in the scrollback
            // for a change they cannot see. An unattached requester compares
            // against "", which matches no real session -- also correctly false.
            RemuxCommand::OnPane { command, .. } | RemuxCommand::OnTab { command, .. } => {
                command.returns_to_live_tail(attached_session)
            }
            RemuxCommand::TabMoveBy(_) | RemuxCommand::PaneEnsureZoom => true,
            RemuxCommand::TabCloseByIndex { session, .. }
            | RemuxCommand::TabCloseById { session, .. }
            | RemuxCommand::TabMoveByIndex { session, .. }
            | RemuxCommand::PaneCloseById { session, .. }
            | RemuxCommand::PaneNewInTab { session, .. }
            // `TabNewInSession` belongs here and not in the `false` group
            // below: `create_tab_in_session` calls `create_tab`, which makes the
            // new tab ACTIVE, then refreshes the target session -- so against
            // the requester's own session it replaces the whole screen, which is
            // a larger change than `PaneNewInTab`, not a smaller one.
            | RemuxCommand::TabNewInSession { session } => session == attached_session,
            RemuxCommand::TabMoveToSession { from, to, .. } => {
                from == attached_session || to == attached_session
            }

            // Entering copy mode or the search prompt FROM a scrolled position
            // is the reason the user scrolled in the first place; snapping
            // would throw away exactly what they scrolled back to reach.
            RemuxCommand::EnterVisualMode | RemuxCommand::EnterSearchMode => false,

            // Moving BETWEEN panes or tabs. A scroll offset belongs to one
            // pane, so leaving that pane does not make its position pointless:
            // the user scrolled a build log back, looked at a second pane, and
            // expects the log where they left it. These commands are still the
            // silent-command hazard the doc comment above describes, because
            // the pane they move focus TO may itself be scrolled and
            // `broadcast_full_render` skips a client whose focused pane is
            // scrolled. [`RemuxCommand::repaints_scrolled_requester`] names
            // them for the targeted repaint that replaces the snap.
            RemuxCommand::PaneFocusLeft
            | RemuxCommand::PaneFocusRight
            | RemuxCommand::PaneFocusUp
            | RemuxCommand::PaneFocusDown
            | RemuxCommand::PaneStackNext
            | RemuxCommand::PaneStackPrev
            | RemuxCommand::TabNext
            | RemuxCommand::TabPrev
            | RemuxCommand::TabGoto(_) => false,

            // Everything else. The rule is "snap when NOT repainting reads as
            // FROZEN", not "snap whenever a cell would differ" -- and the rename
            // arms are where those two part company. `TabRenameByIndex` does
            // repaint the target session (via `refresh_target_session`), so a
            // scrolled client's tab label goes stale until it returns to the
            // tail. That is a cosmetic nit; a session that will not respond is
            // not. Neither is worth the place in the history the user
            // deliberately scrolled back to, so the renames stay here
            // deliberately. Do not extend the rule to them.
            RemuxCommand::TabRename(_)
            | RemuxCommand::TabRenameByIndex { .. }
            | RemuxCommand::TabRenameById { .. }
            | RemuxCommand::PaneRename(_)
            | RemuxCommand::PaneRenameById { .. }
            | RemuxCommand::SessionNew { .. }
            | RemuxCommand::SessionDetach
            | RemuxCommand::SessionRename(_)
            | RemuxCommand::SessionRenameByName { .. }
            | RemuxCommand::SessionList
            | RemuxCommand::SessionSave
            | RemuxCommand::SessionMoveToFolder
            | RemuxCommand::FolderNew(_)
            | RemuxCommand::FolderDelete(_)
            | RemuxCommand::FolderList
            | RemuxCommand::FolderRename { .. }
            | RemuxCommand::FolderMoveSession { .. }
            | RemuxCommand::BufferEditInEditor
            | RemuxCommand::ToggleStyle
            | RemuxCommand::EnterNormal
            | RemuxCommand::EnterCommandMode
            | RemuxCommand::SendKey(_)
            | RemuxCommand::OpenSessionManager
            | RemuxCommand::PaneMenu
            | RemuxCommand::RemoteConnect(_)
            | RemuxCommand::RemoteDisconnect(_) => false,
        }
    }

    /// Whether the requesting client must be repainted on its own after this
    /// command, when the pane it now focuses is scrolled back.
    ///
    /// These commands move focus between panes or tabs without ending any
    /// scroll, so the pane they land on can have a non-zero offset. A client in
    /// that state is skipped by `broadcast_full_render`, which would leave the
    /// active-pane border on the pane focus just left and read as a frozen
    /// session. The requester therefore gets its own frame, composited at its
    /// own per-pane offsets, instead of losing its place in the scrollback to a
    /// snap.
    ///
    /// The set is exactly what [`RemuxCommand::returns_to_live_tail`] no longer
    /// claims: a command that snaps is repainted by the snap itself, and one
    /// that changes neither focus nor tab leaves the frozen-border case
    /// unreachable.
    pub fn repaints_scrolled_requester(&self) -> bool {
        matches!(
            self,
            RemuxCommand::PaneFocusLeft
                | RemuxCommand::PaneFocusRight
                | RemuxCommand::PaneFocusUp
                | RemuxCommand::PaneFocusDown
                | RemuxCommand::PaneStackNext
                | RemuxCommand::PaneStackPrev
                | RemuxCommand::TabNext
                | RemuxCommand::TabPrev
                | RemuxCommand::TabGoto(_)
        )
    }
}

// ---------------------------------------------------------------------------
// Action registry
// ---------------------------------------------------------------------------

/// A client-only action: something a binding (or the command palette) can ask
/// for that has no [`RemuxCommand`] equivalent because it never leaves the
/// client -- it opens an overlay or edits client-side view state.
///
/// The client maps each of these to an `InputAction`; see
/// `crate::client::input::InputHandler::begin_client_action`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientAction {
    /// Open the command palette overlay.
    CommandPaletteOpen,
    /// Open the quick session switcher overlay.
    SessionQuickSwitch,
    /// Open the agent switcher overlay: every pane running an agent, on every
    /// connected server.
    AgentQuickSwitch,
    /// Open the layout switcher overlay for the active tab, or for the View
    /// on screen.
    LayoutQuickSwitch,
    /// Open the tab picker that moves the focused pane to another tab of its
    /// session, or to a new one.
    PaneMoveToTab,
    /// Prompt for a name and create a new (client-side) view.
    ViewNew,
    /// Open the pane picker to add a cell to the active view.
    ViewAddPane,
    /// Prompt for a new name for the active view.
    ViewRename,
    /// Drop the focused cell from the active view.
    ViewRemovePane,
    /// Leave the active view for the focused cell's own pane, in its session
    /// and tab on its own connection.
    ViewGotoTab,
    /// Cycle the active view's layout mode.
    ViewLayoutNext,
    /// Leave the active view (it keeps existing).
    ViewClose,
    /// Delete the active view for everyone.
    ViewDelete,
    /// Toggle the left sidebar's visibility.
    SidebarToggleLeft,
    /// Toggle the right sidebar's visibility.
    SidebarToggleRight,
    /// Toggle the bottom sidebar's visibility.
    SidebarToggleBottom,
    /// Focus the left sidebar, opening it if hidden.
    SidebarFocusLeft,
    /// Focus the right sidebar, opening it if hidden.
    SidebarFocusRight,
    /// Focus the bottom sidebar, opening it if hidden.
    SidebarFocusBottom,
    /// Cycle focus through every visible panel, then back to the content area.
    SidebarCycle,
    /// Repaint the whole screen from the client's own state. The outer
    /// terminal can clear its screen without telling the client (Cmd+K on
    /// macOS), and the diff renderer then repaints only the cells that change.
    Redraw,
    /// Turn mirror mode on or off: typed and pasted input goes to every pane
    /// of the current tab. A client action because only the client knows the
    /// scope to arm.
    MirrorToggle,
}

/// What an action string resolves to: either a command the server executes or
/// a client-only action.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    /// A command to send to the server (some are intercepted client-side
    /// first; see the client's action chain).
    Server(RemuxCommand),
    /// An action the client performs itself.
    Client(ClientAction),
}

/// One entry in the action registry: everything the rest of the program needs
/// to know about a bindable action string.
///
/// This table is the SINGLE source of truth. [`command_names`] is derived from
/// it, [`crate::config::keybindings::resolve_action`] refuses any name that is
/// not in it, and [`crate::config::keybindings::humanize_command`] takes its
/// label overrides from it -- so the palette listing, the parser, the which-key
/// labels and config validation cannot drift apart.
#[derive(Debug, Clone, Copy)]
pub struct ActionSpec {
    /// The PascalCase name a binding string starts with.
    pub name: &'static str,
    /// Argument hint shown in the palette, e.g. `<name>`.
    pub hint: Option<&'static str>,
    /// A representative argument string, so tests can round-trip every
    /// arg-taking entry through the resolver.
    pub sample_args: Option<&'static str>,
    /// `Some` for client-only actions; `None` for server commands.
    pub client: Option<ClientAction>,
    /// Whether the command palette offers this action.
    pub palette: bool,
    /// Which-key label override; `None` falls back to a PascalCase split.
    pub label: Option<&'static str>,
}

impl ActionSpec {
    /// A server command taking no arguments.
    fn server(name: &'static str) -> Self {
        Self {
            name,
            hint: None,
            sample_args: None,
            client: None,
            palette: true,
            label: None,
        }
    }

    /// A client-only action (never takes arguments).
    fn client(name: &'static str, action: ClientAction) -> Self {
        Self {
            client: Some(action),
            ..Self::server(name)
        }
    }

    /// Declare the argument hint shown in the palette and a sample argument
    /// string that makes the action resolvable.
    fn arg(mut self, hint: &'static str, sample_args: &'static str) -> Self {
        self.hint = Some(hint);
        self.sample_args = Some(sample_args);
        self
    }

    /// Hide the action from the command palette.
    fn hidden(mut self) -> Self {
        self.palette = false;
        self
    }

    /// Override the which-key label.
    fn label(mut self, label: &'static str) -> Self {
        self.label = Some(label);
        self
    }
}

/// The action registry: every action string a keybinding or the command
/// palette may name.
///
/// Deliberate exclusions: the explicit-target structural commands
/// (`SessionRenameByName`, `PaneCloseById`, ...) are internal protocol
/// commands issued by the session-manager UI -- a keybinding string cannot
/// supply their structural arguments, so they are not bindable at all.
pub fn action_specs() -> &'static [ActionSpec] {
    static SPECS: std::sync::OnceLock<Vec<ActionSpec>> = std::sync::OnceLock::new();
    SPECS.get_or_init(|| {
        vec![
            ActionSpec::server("TabNew"),
            ActionSpec::server("TabClose"),
            ActionSpec::server("TabRename").arg("<name>", "work"),
            ActionSpec::server("TabGoto").arg("<index>", "0"),
            ActionSpec::server("TabNext"),
            ActionSpec::server("TabPrev"),
            ActionSpec::server("TabMove").arg("<index>", "1"),
            ActionSpec::server("TabMoveBy").arg("<delta>", "-1"),
            ActionSpec::server("PaneNew"),
            ActionSpec::server("PaneClose"),
            ActionSpec::server("PaneSplitVertical"),
            ActionSpec::server("PaneSplitHorizontal"),
            ActionSpec::server("PaneFocusLeft"),
            ActionSpec::server("PaneFocusRight"),
            ActionSpec::server("PaneFocusUp"),
            ActionSpec::server("PaneFocusDown"),
            ActionSpec::server("PaneStackAdd"),
            ActionSpec::server("PaneStackNext"),
            ActionSpec::server("PaneStackPrev"),
            ActionSpec::server("PaneMoveLeft"),
            ActionSpec::server("PaneMoveRight"),
            ActionSpec::server("PaneMoveUp"),
            ActionSpec::server("PaneMoveDown"),
            ActionSpec::server("PaneStackIntoLeft"),
            ActionSpec::server("PaneStackIntoRight"),
            ActionSpec::server("PaneStackIntoUp"),
            ActionSpec::server("PaneStackIntoDown"),
            ActionSpec::server("PaneUnstackLeft"),
            ActionSpec::server("PaneUnstackRight"),
            ActionSpec::server("PaneUnstackUp"),
            ActionSpec::server("PaneUnstackDown"),
            ActionSpec::server("PaneRename").arg("<name>", "shell"),
            ActionSpec::server("PaneToggleZoom"),
            ActionSpec::server("PaneToggleZoomFullscreen"),
            ActionSpec::server("PaneToggleZoomFloat"),
            ActionSpec::server("PaneMenu").label("menu"),
            ActionSpec::server("PaneClear").label("clear pane"),
            ActionSpec::server("PaneClearScrollback").label("clear pane and scrollback"),
            ActionSpec::server("PopupToggle").arg("[float|left|right|top|bottom] [size]", "right"),
            ActionSpec::server("ResizeLeft").arg("<amount>", "5"),
            ActionSpec::server("ResizeRight").arg("<amount>", "5"),
            ActionSpec::server("ResizeUp").arg("<amount>", "5"),
            ActionSpec::server("ResizeDown").arg("<amount>", "5"),
            ActionSpec::server("SessionNew").arg("<name> [folder]", "dev"),
            ActionSpec::server("SessionDetach"),
            ActionSpec::server("SessionRename").arg("<name>", "dev"),
            ActionSpec::server("SessionList"),
            ActionSpec::server("SessionSave"),
            ActionSpec::server("FolderNew").arg("<name>", "projects"),
            ActionSpec::server("FolderDelete").arg("<name>", "projects"),
            ActionSpec::server("FolderList"),
            ActionSpec::server("FolderMoveSession").arg("<session> [folder]", "dev projects"),
            ActionSpec::server("BufferEditInEditor"),
            ActionSpec::server("OpenSessionManager"),
            ActionSpec::server("RemoteConnect").arg("<user@host|alias>", "pi"),
            ActionSpec::server("RemoteDisconnect").arg("<alias|dest>", "pi"),
            ActionSpec::server("SessionMoveToFolder"),
            ActionSpec::server("SessionSwitchLast").label("last session"),
            ActionSpec::server("ToggleStyle"),
            ActionSpec::server("LayoutNext").label("next layout"),
            ActionSpec::server("LayoutSet")
                .arg("<layout>", "grid")
                .label("set layout"),
            ActionSpec::server("SetMaster").label("set master"),
            ActionSpec::server("EnterNormal"),
            ActionSpec::server("EnterCommandMode"),
            ActionSpec::server("EnterVisualMode"),
            ActionSpec::server("EnterSearchMode"),
            // Send raw key bytes to the focused pane. Hidden from the palette:
            // its argument is a key notation, which is a binding-file concept
            // (`SendKey Ctrl-a`), not something to pick from a list.
            ActionSpec::server("SendKey")
                .arg("<key>", "Ctrl-a")
                .hidden(),
            // -- Client-only actions ----------------------------------------
            ActionSpec::client("CommandPaletteOpen", ClientAction::CommandPaletteOpen)
                .label("command palette"),
            ActionSpec::client("SessionQuickSwitch", ClientAction::SessionQuickSwitch)
                .label("switch session"),
            ActionSpec::client("AgentQuickSwitch", ClientAction::AgentQuickSwitch)
                .label("switch agent"),
            ActionSpec::client("LayoutQuickSwitch", ClientAction::LayoutQuickSwitch)
                .label("switch layout"),
            ActionSpec::client("PaneMoveToTab", ClientAction::PaneMoveToTab).label("move to tab"),
            ActionSpec::client("ViewNew", ClientAction::ViewNew).label("new view"),
            ActionSpec::client("ViewAddPane", ClientAction::ViewAddPane).label("add pane"),
            ActionSpec::client("ViewRename", ClientAction::ViewRename).label("rename view"),
            ActionSpec::client("ViewRemovePane", ClientAction::ViewRemovePane).label("remove cell"),
            ActionSpec::client("ViewGotoTab", ClientAction::ViewGotoTab).label("go to tab"),
            ActionSpec::client("ViewLayoutNext", ClientAction::ViewLayoutNext).label("layout next"),
            ActionSpec::client("ViewClose", ClientAction::ViewClose).label("close view"),
            ActionSpec::client("ViewDelete", ClientAction::ViewDelete).label("delete view"),
            ActionSpec::client("SidebarToggleLeft", ClientAction::SidebarToggleLeft)
                .label("toggle left sidebar"),
            ActionSpec::client("SidebarToggleRight", ClientAction::SidebarToggleRight)
                .label("toggle right sidebar"),
            ActionSpec::client("SidebarToggleBottom", ClientAction::SidebarToggleBottom)
                .label("toggle bottom sidebar"),
            ActionSpec::client("SidebarFocusLeft", ClientAction::SidebarFocusLeft)
                .label("focus left sidebar"),
            ActionSpec::client("SidebarFocusRight", ClientAction::SidebarFocusRight)
                .label("focus right sidebar"),
            ActionSpec::client("SidebarFocusBottom", ClientAction::SidebarFocusBottom)
                .label("focus bottom sidebar"),
            ActionSpec::client("SidebarCycle", ClientAction::SidebarCycle)
                .label("cycle sidebar focus"),
            ActionSpec::client("Redraw", ClientAction::Redraw).label("redraw screen"),
            ActionSpec::client("MirrorToggle", ClientAction::MirrorToggle).label("mirror input"),
        ]
    })
}

/// Look up an action name in the registry.
pub fn action_spec(name: &str) -> Option<&'static ActionSpec> {
    action_specs().iter().find(|spec| spec.name == name)
}

/// Return the command names the palette lists (PascalCase strings that
/// [`crate::config::keybindings::resolve_action`] accepts). Commands that take
/// parameters include a hint suffix after a space.
///
/// Derived from [`action_specs`] -- do not maintain a second list here.
pub fn command_names() -> Vec<(&'static str, Option<&'static str>)> {
    action_specs()
        .iter()
        .filter(|spec| spec.palette)
        .map(|spec| (spec.name, spec.hint))
        .collect()
}

// ---------------------------------------------------------------------------
// Session events
// ---------------------------------------------------------------------------

/// Asynchronous events that the server pushes to connected clients.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum SessionEvent {
    SessionCreated(String),
    SessionDeleted(String),
    /// A session was renamed. Sent to every client, so one that names the
    /// session anywhere (the attached session, the last one) can follow it.
    SessionRenamed {
        old: String,
        new: String,
    },
    PaneExited {
        pane_id: PaneId,
        exit_code: i32,
    },
}

// ---------------------------------------------------------------------------
// Wire format helpers -- length-prefixed JSON over Unix sockets
//
// Frame layout: [4 bytes big-endian payload length][JSON payload]
// ---------------------------------------------------------------------------

/// Serialize a message into a length-prefixed JSON frame.
pub fn encode_message<T: Serialize>(msg: &T) -> anyhow::Result<Vec<u8>> {
    let json = serde_json::to_vec(msg)?;
    log::trace!("protocol: encode_message bytes={}", json.len());
    let len = (json.len() as u32).to_be_bytes();
    let mut buf = Vec::with_capacity(4 + json.len());
    buf.extend_from_slice(&len);
    buf.extend_from_slice(&json);
    Ok(buf)
}

/// The largest frame either side reads, from a client, a server or a relay.
///
/// A header is a bare `u32` from a peer that may be garbage or hostile, and
/// without a bound one frame could make a reader hold 4 GiB. The payload is
/// read as it arrives, so the cap bounds what a peer that really sends the
/// bytes can make the reader hold, not what it reserves. It sits far above
/// every real frame: a `FullRender` of a 500x200 terminal in truecolour is about 11 MiB,
/// and 22 MiB if every cell carries a 100-byte hyperlink; a mailbox read is at
/// most 4 MiB of bodies; a paste travels as one `Input` whose JSON byte array
/// costs about 3.6 bytes per pasted byte, so the cap still admits a 64 MiB
/// paste. It is also 0x1000_0000, so any header whose first byte is 0x10 or
/// more is refused, which covers text written into the socket by mistake.
pub const MAX_FRAME_BYTES: usize = 256 * 1024 * 1024;

/// Read the payload length from a 4-byte big-endian header.
pub fn decode_message_length(header: &[u8; 4]) -> usize {
    let len = u32::from_be_bytes(*header) as usize;
    log::trace!("protocol: decode_message_length bytes={}", len);
    len
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reserved_word_as_any_part_is_not_a_valid_host() {
        for host in [
            "user",
            "system-reminder",
            "my_claude",
            "operator_2",
            "developer",
            "USER",
        ] {
            assert!(!valid_host(host), "{host}");
        }
        for host in [
            "users",
            "userland",
            "claudette",
            "lab-2",
            "lab-2.local",
            "mini",
        ] {
            assert!(valid_host(host), "{host}");
        }
    }

    #[test]
    fn valid_name_and_valid_host_share_one_reserved_rule() {
        for word in RESERVED_NAMES {
            for spelled in [word.to_string(), format!("x-{word}"), format!("{word}_2")] {
                assert!(!valid_name(&spelled) && !valid_host(&spelled), "{spelled}");
                assert!(reserved_part(&spelled).is_some(), "{spelled}");
            }
        }
    }

    #[test]
    fn agent_entry_decodes_without_the_messaging_fields() {
        let entry: AgentEntry = serde_json::from_str(
            r#"{"pane_id":4,"session":"main","tab_index":0,"command":"claude","state":"Idle"}"#,
        )
        .unwrap();
        assert_eq!((entry.name, entry.unread), (None, 0));
    }

    #[test]
    fn reserved_names_are_not_valid_names() {
        for word in RESERVED_NAMES {
            assert!(!valid_name(word), "{word}");
            assert!(bad_name_reason(word).contains("reserved"), "{word}");
        }
        for name in ["my-user", "claude-2", "dev_operator", "a-anthropic-b"] {
            assert!(!valid_name(name), "a reserved part: {name}");
            assert!(bad_name_reason(name).contains("reserved"), "{name}");
        }
        for name in ["user1", "users", "claudes", "alpha", "dev-ops"] {
            assert!(valid_name(name), "whole parts, not prefixes: {name}");
        }
        assert!(bad_name_reason("Alpha").contains("[a-z]"));
    }

    fn hidden(s: &str) -> Vec<char> {
        hidden_chars(s).map(|(_, c)| c).collect()
    }

    #[test]
    fn the_invisible_set_is_default_ignorable_plus_the_separators() {
        for c in [
            '\u{AD}',
            '\u{34F}',
            '\u{61C}',
            '\u{115F}',
            '\u{1160}',
            '\u{17B4}',
            '\u{17B5}',
            '\u{180B}',
            '\u{180F}',
            '\u{200B}',
            '\u{200D}',
            '\u{200F}',
            '\u{2028}',
            '\u{2029}',
            '\u{202A}',
            '\u{202E}',
            '\u{2060}',
            '\u{2065}',
            '\u{206F}',
            '\u{3164}',
            '\u{FE00}',
            '\u{FE0F}',
            '\u{FEFF}',
            '\u{FFA0}',
            '\u{FFF0}',
            '\u{FFF8}',
            '\u{FFF9}',
            '\u{FFFB}',
            '\u{1BCA0}',
            '\u{1BCA3}',
            '\u{1D173}',
            '\u{1D17A}',
            '\u{E0000}',
            '\u{E0041}',
            '\u{E007F}',
            '\u{E0100}',
            '\u{E0FFF}',
            '\u{600}',
            '\u{605}',
            '\u{6DD}',
            '\u{70F}',
            '\u{890}',
            '\u{891}',
            '\u{8E2}',
            '\u{110BD}',
            '\u{110CD}',
            '\u{13430}',
            '\u{1343F}',
        ] {
            assert!(is_invisible(c), "{c:?}");
        }
        for c in [
            'a',
            ' ',
            '\u{606}',
            '\u{6DE}',
            '\u{892}',
            '\u{8E3}',
            '\u{13440}',
            '\u{1342F}',
            '\u{AC}',
            '\u{AE}',
            '\u{34E}',
            '\u{350}',
            '\u{1161}',
            '\u{180A}',
            '\u{200A}',
            '\u{2010}',
            '\u{2027}',
            '\u{202F}',
            '\u{205F}',
            '\u{2070}',
            '\u{3165}',
            '\u{FDFF}',
            '\u{FE10}',
            '\u{FFFC}',
            '\u{FFFD}',
            '\u{1D172}',
            '\u{1D17B}',
            '\u{DFFFF}',
            '\u{E1000}',
            '\u{1F469}',
        ] {
            assert!(!is_invisible(c), "{c:?}");
        }
    }

    #[test]
    fn a_joiner_or_selector_is_allowed_singly_where_it_attaches() {
        for ok in [
            "love \u{2764}\u{FE0F}",
            "\u{2764}\u{FE0F} after",
            "\u{2764}\u{FE0E}\n",
            "dev \u{1F469}\u{200D}\u{1F4BB}",
            "family \u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}",
            "\u{645}\u{6CC}\u{200C}\u{62E}\u{648}\u{627}\u{647}\u{645}",
            "\u{43F}\u{435}\u{440}\u{435}\u{AD}\u{43D}\u{43E}\u{441}",
        ] {
            assert_eq!(hidden(ok), Vec::<char>::new(), "{ok:?}");
        }
        for (bad, want) in [
            ("\u{200D}lead", vec!['\u{200D}']),
            ("trail\u{200D}", vec!['\u{200D}']),
            ("a\u{200D}\u{200D}b", vec!['\u{200D}', '\u{200D}']),
            ("a \u{200C}\n", vec!['\u{200C}']),
            ("\u{FE0F}", vec!['\u{FE0F}']),
            ("a\u{FE0F}\u{FE0F}", vec!['\u{FE0F}', '\u{FE0F}']),
            ("a\t\u{AD}b", vec!['\u{AD}']),
            ("a\u{200B}b", vec!['\u{200B}']),
            ("a\u{202E}b", vec!['\u{202E}']),
            ("a\u{E0041}", vec!['\u{E0041}']),
        ] {
            assert_eq!(hidden(bad), want, "{bad:?}");
        }
    }

    #[test]
    fn plain_ascii_admits_no_invisible_character() {
        for (bad, want) in [
            ("a\u{200D}b", vec!['\u{200D}']),
            ("a\u{200C}b", vec!['\u{200C}']),
            ("a\u{FE0F}", vec!['\u{FE0F}']),
            ("a\u{FE0E}b", vec!['\u{FE0E}']),
            ("a \u{AD} b", vec!['\u{AD}']),
            ("1\u{FE0F}", vec!['\u{FE0F}']),
            ("x\u{FE0F}\u{20E3}", vec!['\u{FE0F}']),
            ("Silben\u{AD}trennung", vec!['\u{AD}']),
        ] {
            assert_eq!(hidden(bad), want, "{bad:?}");
        }
    }

    #[test]
    fn the_text_that_needs_one_keeps_it() {
        for ok in [
            "#\u{FE0F}\u{20E3} and 1\u{FE0F}\u{20E3}",
            "\u{1F1FA}\u{1F1F8}",
            "\u{1F926}\u{200D}\u{2642}\u{FE0F}",
            "\u{645}\u{6CC}\u{200C}\u{62E}\u{648}\u{627}\u{647}\u{645}",
            "\u{43F}\u{435}\u{440}\u{435}\u{AD}\u{43D}\u{43E}\u{441}",
            "\u{2764}\u{FE0F}",
            "\u{1F3F3}\u{FE0F}\u{200D}\u{1F308}",
        ] {
            assert_eq!(hidden(ok), Vec::<char>::new(), "{ok:?}");
        }
        assert_eq!(hidden("\u{4E2D}\u{FE0F}\u{6587}"), ['\u{FE0F}']);
        assert_eq!(hidden("\u{645}\u{FE0E}\u{6CC}"), ['\u{FE0E}']);
        assert_eq!(hidden("\u{13000}\u{13430}\u{13001}"), ['\u{13430}']);
        assert_eq!(hidden("\u{600}12"), ['\u{600}']);
    }

    #[test]
    fn a_selector_then_a_joiner_between_bases_is_allowed() {
        for ok in [
            "\u{1F3F3}\u{FE0F}\u{200D}\u{1F308}",
            "\u{2764}\u{FE0F}\u{200D}\u{1F525}",
            "\u{1F926}\u{200D}\u{2642}\u{FE0F}",
            "x \u{1F3F3}\u{FE0E}\u{200D}\u{1F308} y",
        ] {
            assert_eq!(hidden(ok), Vec::<char>::new(), "{ok:?}");
        }
        for (bad, want) in [
            ("a\u{FE0F}\u{200D}", vec!['\u{FE0F}', '\u{200D}']),
            ("\u{FE0F}\u{200D}b", vec!['\u{FE0F}', '\u{200D}']),
            (
                "a\u{FE0F}\u{200D}\u{200D}b",
                vec!['\u{FE0F}', '\u{200D}', '\u{200D}'],
            ),
            (
                "a\u{FE0F}\u{FE0F}\u{200D}b",
                vec!['\u{FE0F}', '\u{FE0F}', '\u{200D}'],
            ),
            ("a\u{FE0F}\u{200C}b", vec!['\u{FE0F}', '\u{200C}']),
        ] {
            assert_eq!(hidden(bad), want, "{bad:?}");
        }
    }

    fn addr(host: Option<&str>, target: Target) -> Address {
        Address {
            host: host.map(str::to_string),
            target,
        }
    }

    #[test]
    fn an_error_code_is_optional_on_the_wire_and_survives_a_round_trip() {
        let old: ServerMessage = serde_json::from_str(r#"{"Error":{"message":"x"}}"#).unwrap();
        assert!(matches!(old, ServerMessage::Error { code: None, .. }));
        let refused = ServerMessage::refused("no_such_target", "no such target: %9");
        let back: ServerMessage =
            serde_json::from_str(&serde_json::to_string(&refused).unwrap()).unwrap();
        match back {
            ServerMessage::Error { message, code, .. } => {
                assert_eq!(code.as_deref(), Some("no_such_target"));
                assert_eq!(message, "no such target: %9");
            }
            other => panic!("unexpected variant: {other:?}"),
        }
    }

    #[test]
    fn an_inbound_message_round_trips_and_is_a_push() {
        let inbound = ServerMessage::MsgInbound {
            to: Target::Name("lead".into()),
            body: "RE:one".into(),
            deliver: Deliver::Mailbox,
            reply_to: Some(MsgRef {
                host: Some("laptop".into()),
                id: 4,
            }),
            origin: Origin {
                host: "mini".into(),
                pane_id: 2,
                name: Some("beta".into()),
                session: "main".into(),
                id: 9,
            },
            req: 3,
        };
        let json = serde_json::to_value(&inbound).unwrap();
        let back: ServerMessage = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(serde_json::to_value(&back).unwrap(), json);
        assert!(
            back.is_push(),
            "a reader waiting for an answer must skip it"
        );
        assert_eq!(back.variant_name(), "MsgInbound");
    }

    #[test]
    fn an_inbound_ack_needs_only_its_req() {
        let ack: ClientMessage = serde_json::from_str(r#"{"MsgInboundAck":{"req":3}}"#).unwrap();
        assert!(matches!(
            ack,
            ClientMessage::MsgInboundAck {
                req: 3,
                id: None,
                pane_id: None,
                code: None,
                message: None
            }
        ));
        let stored = ClientMessage::MsgInboundAck {
            req: 3,
            id: Some(12),
            pane_id: Some(1),
            code: None,
            message: None,
        };
        let json = serde_json::to_value(&stored).unwrap();
        let back: ClientMessage = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(serde_json::to_value(&back).unwrap(), json);
    }

    #[test]
    fn the_messaging_frames_round_trip_and_default_their_optional_fields() {
        let send: ClientMessage = serde_json::from_str(
            r#"{"MsgSend":{"to":{"host":null,"target":{"Pane":7}},"body":"hi","deliver":"Auto"}}"#,
        )
        .unwrap();
        match send {
            ClientMessage::MsgSend {
                to,
                deliver,
                reply_to,
                pane_hint,
                defer,
                timeout_ms,
                wait,
                ..
            } => {
                assert_eq!(to.to_string(), "%7");
                assert_eq!(deliver, Deliver::Auto);
                assert_eq!((reply_to, pane_hint), (None, None));
                assert_eq!((defer, timeout_ms, wait), (false, None, false));
            }
            other => panic!("unexpected variant: {other:?}"),
        }
        let read: ClientMessage = serde_json::from_str(r#"{"MsgRead":{}}"#).unwrap();
        assert!(matches!(
            read,
            ClientMessage::MsgRead {
                pane: None,
                all: false,
                peek: false,
                wait_ms: None,
                pane_hint: None
            }
        ));
        let sent = ServerMessage::MsgSent {
            req: None,
            id: 1,
            to: Resolved {
                host: None,
                pane_id: 7,
                name: Some("beta".into()),
            },
            delivery: Delivery::Mailbox,
            reason: Some("agent_blocked".into()),
            timed_out: true,
            final_state: None,
        };
        let back: ServerMessage =
            serde_json::from_str(&serde_json::to_string(&sent).unwrap()).unwrap();
        assert!(matches!(
            back,
            ServerMessage::MsgSent {
                id: 1,
                delivery: Delivery::Mailbox,
                timed_out: true,
                ..
            }
        ));
        let old_sent: ServerMessage = serde_json::from_str(
            r#"{"MsgSent":{"id":2,"to":{"host":null,"pane_id":7,"name":null},"delivery":"Submitted"}}"#,
        )
        .unwrap();
        assert!(matches!(
            old_sent,
            ServerMessage::MsgSent {
                id: 2,
                timed_out: false,
                final_state: None,
                ..
            }
        ));
        let waited = ServerMessage::MsgSent {
            req: None,
            id: 3,
            to: Resolved {
                host: None,
                pane_id: 7,
                name: None,
            },
            delivery: Delivery::Submitted,
            reason: None,
            timed_out: false,
            final_state: Some(AgentState::NeedsInput),
        };
        let back: ServerMessage =
            serde_json::from_str(&serde_json::to_string(&waited).unwrap()).unwrap();
        assert!(matches!(
            back,
            ServerMessage::MsgSent {
                id: 3,
                final_state: Some(AgentState::NeedsInput),
                ..
            }
        ));
        let deferred: ClientMessage = serde_json::from_str(
            r#"{"MsgSend":{"to":{"host":null,"target":{"Pane":7}},"body":"hi","deliver":"Submit","defer":true,"timeout_ms":1500}}"#,
        )
        .unwrap();
        assert!(matches!(
            deferred,
            ClientMessage::MsgSend {
                defer: true,
                timeout_ms: Some(1500),
                wait: false,
                ..
            }
        ));
        let waiting: ClientMessage = serde_json::from_str(
            r#"{"MsgSend":{"to":{"host":null,"target":{"Pane":7}},"body":"hi","deliver":"Submit","wait":true}}"#,
        )
        .unwrap();
        assert!(matches!(
            waiting,
            ClientMessage::MsgSend {
                wait: true,
                defer: false,
                ..
            }
        ));
    }

    #[test]
    fn msg_ack_defaults_to_naming_nothing_in_the_callers_own_mailbox() {
        let ack: ClientMessage = serde_json::from_str(r#"{"MsgAck":{}}"#).unwrap();
        assert!(matches!(
            ack,
            ClientMessage::MsgAck {
                pane: None,
                ref ids,
                all: false,
                pane_hint: None
            } if ids.is_empty()
        ));
        let acked = ServerMessage::MsgAcked { pane: 4, count: 2 };
        let back: ServerMessage =
            serde_json::from_str(&serde_json::to_string(&acked).unwrap()).unwrap();
        assert!(matches!(
            back,
            ServerMessage::MsgAcked { pane: 4, count: 2 }
        ));
    }

    #[test]
    fn agent_name_decodes_without_a_pane_and_a_status_entry_round_trips() {
        let named: ClientMessage =
            serde_json::from_str(r#"{"AgentName":{"name":"alpha"}}"#).unwrap();
        assert!(matches!(
            named,
            ClientMessage::AgentName {
                ref name,
                pane: None,
                pane_hint: None
            } if name.as_deref() == Some("alpha")
        ));
        let wait: ClientMessage = serde_json::from_str(
            r#"{"AgentWait":{"target":{"host":null,"target":{"Pane":7}},"state":"NeedsInput"}}"#,
        )
        .unwrap();
        assert!(matches!(
            wait,
            ClientMessage::AgentWait {
                state: AgentState::NeedsInput,
                timeout_ms: None,
                ..
            }
        ));
        let waited = ServerMessage::AgentWaited {
            target: Resolved {
                host: None,
                pane_id: 7,
                name: None,
            },
            state: Some(AgentState::Working),
            timed_out: true,
            req: None,
        };
        let back: ServerMessage =
            serde_json::from_str(&serde_json::to_string(&waited).unwrap()).unwrap();
        assert!(matches!(
            back,
            ServerMessage::AgentWaited {
                state: Some(AgentState::Working),
                timed_out: true,
                ..
            }
        ));
        assert!(
            !back.is_push(),
            "an answer, so a one-shot request waits for it"
        );
        let status: ClientMessage = serde_json::from_str(r#"{"AgentStatus":{}}"#).unwrap();
        assert!(matches!(
            status,
            ClientMessage::AgentStatus {
                target: None,
                req: None
            }
        ));
        let entry = PaneStatusEntry {
            pane_id: 4,
            session: "main".into(),
            tab_index: 1,
            command: Some("claude".into()),
            state: Some(AgentState::Working),
            name: Some("alpha".into()),
            unread: 2,
            host: None,
        };
        let list = ServerMessage::AgentStatusList {
            panes: vec![entry.clone()],
            req: None,
        };
        let back: ServerMessage =
            serde_json::from_str(&serde_json::to_string(&list).unwrap()).unwrap();
        match back {
            ServerMessage::AgentStatusList { panes, .. } => assert_eq!(panes, vec![entry]),
            other => panic!("unexpected variant: {other:?}"),
        }
    }

    #[test]
    fn an_agent_request_carries_a_req_over_a_link_and_none_without() {
        let target = Some(Address {
            host: None,
            target: Target::Pane(7),
        });
        let mut status = ClientMessage::AgentStatus { target, req: None };
        status.set_req(3);
        let back: ClientMessage =
            serde_json::from_str(&serde_json::to_string(&status).unwrap()).unwrap();
        assert!(matches!(
            back,
            ClientMessage::AgentStatus { req: Some(3), .. }
        ));
        let mut ping = ClientMessage::Ping { nonce: 1 };
        ping.set_req(3);
        assert!(matches!(ping, ClientMessage::Ping { nonce: 1 }));

        let answer = ServerMessage::AgentStatusList {
            panes: vec![],
            req: None,
        }
        .with_req(Some(3));
        assert_eq!(answer.req(), Some(3));
        let waited = ServerMessage::AgentWaited {
            target: Resolved {
                host: None,
                pane_id: 7,
                name: None,
            },
            state: None,
            timed_out: false,
            req: None,
        };
        assert_eq!(waited.with_req(Some(4)).req(), Some(4));
        assert_eq!(ServerMessage::Pong { nonce: 1 }.req(), None);
    }

    #[test]
    fn a_status_entry_from_an_older_server_has_no_host() {
        let entry: PaneStatusEntry = serde_json::from_str(
            r#"{"pane_id":4,"session":"main","tab_index":0,"command":null,"state":null,"name":null,"unread":0}"#,
        )
        .unwrap();
        assert_eq!(entry.host, None);
    }

    #[test]
    fn address_parses_every_spelling() {
        let name = || Target::Name("alpha".into());
        assert_eq!("alpha".parse(), Ok(addr(None, name())));
        assert_eq!("%7".parse(), Ok(addr(None, Target::Pane(7))));
        assert_eq!("mini:alpha".parse(), Ok(addr(Some("mini"), name())));
        assert_eq!("mini:%7".parse(), Ok(addr(Some("mini"), Target::Pane(7))));
        assert_eq!(
            "a-b_9".parse(),
            Ok(addr(None, Target::Name("a-b_9".into())))
        );
    }

    #[test]
    fn address_rejects_the_malformed() {
        let too_long = format!("a{}", "b".repeat(32));
        for bad in [
            "",
            "%x",
            "%",
            "%-1",
            "a:b:c",
            "Alpha",
            "-a",
            "9a",
            "a b",
            &too_long,
            "mini:",
            ":alpha",
            "mi ni:alpha",
            ".mini:alpha",
            "-mini:alpha",
            "-oProxyCommand:%1",
            "..:%1",
        ] {
            assert!(bad.parse::<Address>().is_err(), "{bad:?} parsed");
        }
        assert!(format!("a{}", "b".repeat(31)).parse::<Address>().is_ok());
    }

    #[test]
    fn address_display_is_the_inverse_of_parse() {
        for s in ["alpha", "%7", "mini:alpha", "mini:%7", "lab-2.local:%0"] {
            assert_eq!(s.parse::<Address>().unwrap().to_string(), s);
        }
    }

    #[test]
    fn a_message_round_trips_through_json_from_either_sender() {
        for from in [
            Sender::Pane {
                pane_id: 3,
                name: Some("lead".into()),
                session: "main".into(),
            },
            Sender::Remote {
                host: "mini".into(),
                pane_id: 9,
                name: None,
                session: "build".into(),
            },
        ] {
            let msg = Message {
                origin: None,
                id: 42,
                from,
                to: 7,
                body: "hello\nworld".into(),
                created_ms: 1_000,
                expires_ms: 2_000,
                state: MsgState::Submitted,
                reply_to: Some(MsgRef {
                    host: Some("mini".into()),
                    id: 5,
                }),
            };
            let json = serde_json::to_string(&msg).unwrap();
            assert_eq!(serde_json::from_str::<Message>(&json).unwrap(), msg);
        }
    }

    #[test]
    fn a_remote_sender_from_before_its_session_was_carried_still_decodes() {
        let old: Sender =
            serde_json::from_str(r#"{"Remote":{"host":"mini","pane_id":9,"name":"beta"}}"#)
                .unwrap();
        assert_eq!(
            old,
            Sender::Remote {
                host: "mini".into(),
                pane_id: 9,
                name: Some("beta".into()),
                session: String::new(),
            }
        );
    }

    #[test]
    fn round_trip_client_message() {
        let msg = ClientMessage::Attach {
            session_name: "main".into(),
        };
        let encoded = encode_message(&msg).unwrap();
        let len = decode_message_length(encoded[..4].try_into().unwrap());
        let decoded: ClientMessage = serde_json::from_slice(&encoded[4..4 + len]).unwrap();
        match decoded {
            ClientMessage::Attach { session_name } => assert_eq!(session_name, "main"),
            other => panic!("unexpected variant: {other:?}"),
        }
    }

    #[test]
    fn round_trip_server_message() {
        let msg = ServerMessage::Error {
            req: None,
            message: "not found".into(),
            code: None,
        };
        let encoded = encode_message(&msg).unwrap();
        let len = decode_message_length(encoded[..4].try_into().unwrap());
        let decoded: ServerMessage = serde_json::from_slice(&encoded[4..4 + len]).unwrap();
        match decoded {
            ServerMessage::Error { message, .. } => assert_eq!(message, "not found"),
            other => panic!("unexpected variant: {other:?}"),
        }
    }

    /// A server that predates the field sends no `status`; the frame must
    /// still decode, as `None`. And the field survives a round trip, since the
    /// client draws its own bar from it.
    #[test]
    fn a_frame_status_decodes_both_ways() {
        let old = r#"{"RenderDiff":{"changes":[],"cursor_x":0,"cursor_y":0,"cursor_visible":true,"cursor_style":0,"focused_pane_rect":null}}"#;
        match serde_json::from_str::<ServerMessage>(old).unwrap() {
            ServerMessage::RenderDiff { status, .. } => assert_eq!(status, None),
            other => panic!("unexpected variant: {other:?}"),
        }
        let info = StatusInfo {
            mode: "NORMAL".into(),
            session_name: "main".into(),
            tabs: vec![(
                "one".into(),
                false,
                crate::server::session::TabActivity::Bell,
            )],
            layout_mode: "bsp".into(),
            search_info: Some((1, 4)),
        };
        let msg = ServerMessage::FullRender {
            cells: Vec::new(),
            cursor_x: 0,
            cursor_y: 0,
            cursor_visible: false,
            cursor_style: 0,
            focused_pane_rect: None,
            application_cursor_keys: false,
            bracketed_paste: true,
            viewport_top: 0,
            scroll_offset: 0,
            status: Some(info.clone()),
            popup: None,
            live_popups: Vec::new(),
            float_zoom: false,
        };
        let json = serde_json::to_string(&msg).unwrap();
        match serde_json::from_str::<ServerMessage>(&json).unwrap() {
            ServerMessage::FullRender { status, .. } => assert_eq!(status, Some(info)),
            other => panic!("unexpected variant: {other:?}"),
        }
    }

    #[test]
    fn render_cell_width_defaults_to_one_when_absent() {
        // A peer that predates the `width` field omits it on the wire; it must
        // decode as normal (single-column) width via the serde default.
        let json = r#"{"c":"a","fg":"Default","bg":"Default","bold":false,"italic":false,"underline":false}"#;
        let cell: RenderCell = serde_json::from_str(json).unwrap();
        assert_eq!(cell.width, 1);

        // A present width field is preserved through a round trip.
        let wide = RenderCell {
            c: '中',
            width: 2,
            ..RenderCell::default()
        };
        let encoded = serde_json::to_string(&wide).unwrap();
        let decoded: RenderCell = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded.width, 2);
    }

    #[test]
    fn round_trip_command() {
        let msg = ClientMessage::Command(RemuxCommand::TabNew);
        let encoded = encode_message(&msg).unwrap();
        let len = decode_message_length(encoded[..4].try_into().unwrap());
        let decoded: ClientMessage = serde_json::from_slice(&encoded[4..4 + len]).unwrap();
        match decoded {
            ClientMessage::Command(RemuxCommand::TabNew) => {}
            other => panic!("unexpected variant: {other:?}"),
        }
    }

    #[test]
    fn round_trip_explicit_target_commands() {
        // Each explicit-target command must survive a length-prefixed JSON
        // round trip wrapped in a ClientMessage::Command, exactly as it travels
        // on the wire between the session-manager client and the daemon.
        let cases = vec![
            RemuxCommand::SessionRenameByName {
                old: "old".into(),
                new: "new".into(),
            },
            RemuxCommand::FolderRename {
                old: "work".into(),
                new: "play".into(),
            },
            RemuxCommand::TabNewInSession {
                session: "main".into(),
            },
            RemuxCommand::TabRenameByIndex {
                session: "main".into(),
                tab_index: 2,
                name: "logs".into(),
            },
            RemuxCommand::PaneNewInTab {
                session: "main".into(),
                tab_index: 1,
            },
            RemuxCommand::PaneCloseById {
                session: "main".into(),
                pane_id: 42,
            },
            RemuxCommand::PaneRenameById {
                session: "main".into(),
                pane_id: 42,
                name: "editor".into(),
            },
            RemuxCommand::TabMoveByIndex {
                session: "main".into(),
                tab_index: 3,
                delta: -1,
            },
            RemuxCommand::PaneMoveToTabTarget {
                tab_id: Some(7),
                session: None,
            },
            RemuxCommand::PaneMoveToTabTarget {
                tab_id: None,
                session: None,
            },
            RemuxCommand::PaneMoveToTabTarget {
                tab_id: Some(7),
                session: Some("other".into()),
            },
            RemuxCommand::PaneMoveToTabTarget {
                tab_id: None,
                session: Some("other".into()),
            },
        ];

        for cmd in cases {
            let msg = ClientMessage::Command(cmd.clone());
            let encoded = encode_message(&msg).unwrap();
            let len = decode_message_length(encoded[..4].try_into().unwrap());
            let decoded: ClientMessage = serde_json::from_slice(&encoded[4..4 + len]).unwrap();
            match decoded {
                ClientMessage::Command(decoded_cmd) => assert_eq!(decoded_cmd, cmd),
                other => panic!("unexpected variant: {other:?}"),
            }
        }
    }

    #[test]
    fn encode_length_is_correct() {
        let msg = ClientMessage::Detach;
        let encoded = encode_message(&msg).unwrap();
        let len = decode_message_length(encoded[..4].try_into().unwrap());
        assert_eq!(len, encoded.len() - 4);
    }

    #[test]
    fn render_cell_default() {
        let cell = RenderCell::default();
        assert_eq!(cell.c, ' ');
        assert_eq!(cell.fg, CellColor::Default);
        assert!(!cell.bold);
        assert!(cell.combining.is_empty());
    }

    #[test]
    fn render_cell_empty_combining_is_not_serialized() {
        // The overwhelmingly common case (no combining marks) must add zero wire
        // bytes: `skip_serializing_if` omits the field from the JSON entirely.
        let cell = RenderCell::default();
        let json = serde_json::to_string(&cell).unwrap();
        assert!(
            !json.contains("combining"),
            "empty combining must be skipped, got: {json}"
        );

        // Absent on the wire decodes back to an empty vec via serde default.
        let decoded: RenderCell = serde_json::from_str(&json).unwrap();
        assert!(decoded.combining.is_empty());
    }

    #[test]
    fn render_cell_combining_round_trips() {
        // A decomposed `é` (base 'e' + U+0301) round-trips with its marks.
        let cell = RenderCell {
            c: 'e',
            combining: vec!['\u{301}'],
            ..RenderCell::default()
        };
        let json = serde_json::to_string(&cell).unwrap();
        assert!(json.contains("combining"));
        let decoded: RenderCell = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.c, 'e');
        assert_eq!(decoded.combining, vec!['\u{301}']);
    }

    #[test]
    fn round_trip_mouse_click() {
        let msg = ClientMessage::MouseClick {
            x: 42,
            y: 10,
            pane_id: None,
            release: false,
            popup: false,
        };
        let encoded = encode_message(&msg).unwrap();
        let len = decode_message_length(encoded[..4].try_into().unwrap());
        let decoded: ClientMessage = serde_json::from_slice(&encoded[4..4 + len]).unwrap();
        match decoded {
            ClientMessage::MouseClick {
                x,
                y,
                pane_id,
                release,
                popup,
            } => {
                assert!(!popup);
                assert_eq!(x, 42);
                assert_eq!(y, 10);
                assert_eq!(pane_id, None);
                assert!(!release);
            }
            other => panic!("unexpected variant: {other:?}"),
        }
    }

    /// The button-up half of a click round-trips, and the wheel carries the
    /// position a mouse report needs. Both are `#[serde(default)]` additions, so
    /// a payload from an older peer still decodes -- to the press-at-origin
    /// meaning it always had, which is what keeps them off `PROTOCOL_VERSION`.
    #[test]
    fn mouse_release_and_wheel_position_round_trip_and_default() {
        let msg = ClientMessage::MouseClick {
            x: 4,
            y: 5,
            pane_id: Some(9),
            release: true,
            popup: false,
        };
        let encoded = encode_message(&msg).unwrap();
        let len = decode_message_length(encoded[..4].try_into().unwrap());
        match serde_json::from_slice::<ClientMessage>(&encoded[4..4 + len]).unwrap() {
            ClientMessage::MouseClick { release, .. } => assert!(release),
            other => panic!("unexpected variant: {other:?}"),
        }
        let legacy = br#"{"MouseClick":{"x":1,"y":2,"pane_id":3}}"#;
        match serde_json::from_slice::<ClientMessage>(legacy).unwrap() {
            ClientMessage::MouseClick { release, .. } => assert!(!release),
            other => panic!("unexpected variant: {other:?}"),
        }

        let msg = ClientMessage::ScrollPane {
            pane_id: 3,
            up: true,
            lines: 3,
            x: 11,
            y: 7,
        };
        let encoded = encode_message(&msg).unwrap();
        let len = decode_message_length(encoded[..4].try_into().unwrap());
        match serde_json::from_slice::<ClientMessage>(&encoded[4..4 + len]).unwrap() {
            ClientMessage::ScrollPane { x, y, .. } => assert_eq!((x, y), (11, 7)),
            other => panic!("unexpected variant: {other:?}"),
        }
        let legacy = br#"{"ScrollPane":{"pane_id":3,"up":false,"lines":3}}"#;
        match serde_json::from_slice::<ClientMessage>(legacy).unwrap() {
            ClientMessage::ScrollPane { x, y, .. } => assert_eq!((x, y), (0, 0)),
            other => panic!("unexpected variant: {other:?}"),
        }
    }

    /// The `files` panel's `~` needs the SERVER's home, and it rides on the
    /// listing. Both directions of the compatibility claim that keeps it off
    /// `PROTOCOL_VERSION` are checked here, because only one of them is about
    /// the new field at all:
    ///
    /// - a NEW client reading an OLD server's listing: no `home` key, decodes to
    ///   `None`, and the panel shows the full path exactly as before;
    /// - an OLD client reading a NEW server's listing: modelled by decoding a
    ///   payload carrying a key this build has never heard of, since that is
    ///   precisely what `home` is to a peer built before it. Decoding `home`
    ///   with a deserializer that knows `home` would prove nothing.
    #[test]
    fn directory_listing_home_round_trips_and_defaults() {
        let msg = ServerMessage::DirectoryListing {
            path: "/home/me/w".to_string(),
            entries: Vec::new(),
            error: None,
            truncated: false,
            home: Some("/home/me".to_string()),
        };
        let encoded = encode_message(&msg).unwrap();
        let len = decode_message_length(encoded[..4].try_into().unwrap());
        match serde_json::from_slice::<ServerMessage>(&encoded[4..4 + len]).unwrap() {
            ServerMessage::DirectoryListing { home, .. } => {
                assert_eq!(home.as_deref(), Some("/home/me"));
            }
            other => panic!("unexpected variant: {other:?}"),
        }

        let legacy =
            br#"{"DirectoryListing":{"path":"/w","entries":[],"error":null,"truncated":false}}"#;
        match serde_json::from_slice::<ServerMessage>(legacy).unwrap() {
            ServerMessage::DirectoryListing { home, path, .. } => {
                assert_eq!(home, None, "an older server's listing must still decode");
                assert_eq!(path, "/w");
            }
            other => panic!("unexpected variant: {other:?}"),
        }

        let from_the_future = br#"{"DirectoryListing":{"path":"/w","entries":[],"error":null,"truncated":false,"home":"/home/me","some_field_added_later":7}}"#;
        match serde_json::from_slice::<ServerMessage>(from_the_future).unwrap() {
            ServerMessage::DirectoryListing { path, .. } => assert_eq!(path, "/w"),
            other => panic!("unexpected variant: {other:?}"),
        }
    }

    /// A pane-scoped gesture round-trips its target, and a payload written by an
    /// older peer (no `pane_id` at all) still decodes -- as the session-scoped
    /// `None`, which is what keeps the change off `PROTOCOL_VERSION`.
    #[test]
    fn mouse_pane_id_round_trips_and_defaults() {
        let msg = ClientMessage::MouseDrag {
            start_x: 1,
            start_y: 2,
            end_x: 3,
            end_y: 4,
            is_final: true,
            pane_id: Some(77),
            popup: false,
        };
        let encoded = encode_message(&msg).unwrap();
        let len = decode_message_length(encoded[..4].try_into().unwrap());
        let decoded: ClientMessage = serde_json::from_slice(&encoded[4..4 + len]).unwrap();
        match decoded {
            ClientMessage::MouseDrag { pane_id, .. } => assert_eq!(pane_id, Some(77)),
            other => panic!("unexpected variant: {other:?}"),
        }

        let legacy = br#"{"MouseClick":{"x":1,"y":2}}"#;
        match serde_json::from_slice::<ClientMessage>(legacy).unwrap() {
            ClientMessage::MouseClick { pane_id, .. } => assert_eq!(pane_id, None),
            other => panic!("unexpected variant: {other:?}"),
        }
        let legacy =
            br#"{"MouseDrag":{"start_x":1,"start_y":2,"end_x":3,"end_y":4,"is_final":false}}"#;
        match serde_json::from_slice::<ClientMessage>(legacy).unwrap() {
            ClientMessage::MouseDrag { pane_id, .. } => assert_eq!(pane_id, None),
            other => panic!("unexpected variant: {other:?}"),
        }
    }

    /// The bodies a protocol-16 peer writes (no `session`, no `pane`) still
    /// decode, as `None`.
    #[test]
    fn move_session_and_cli_spawn_pane_default_to_none() {
        let legacy = br#"{"Command":{"PaneMoveToTabTarget":{"tab_id":null}}}"#;
        match serde_json::from_slice::<ClientMessage>(legacy).unwrap() {
            ClientMessage::Command(cmd) => assert_eq!(
                cmd,
                RemuxCommand::PaneMoveToTabTarget {
                    tab_id: None,
                    session: None,
                }
            ),
            other => panic!("unexpected variant: {other:?}"),
        }

        let legacy = br#"{"CliSpawn":{"session":"main","placement":"SplitBelow"}}"#;
        match serde_json::from_slice::<ClientMessage>(legacy).unwrap() {
            ClientMessage::CliSpawn {
                session,
                placement,
                argv,
                cwd,
                pane,
            } => {
                assert_eq!(session, "main");
                assert_eq!(placement, CliPlacement::SplitBelow);
                assert!(argv.is_empty());
                assert_eq!(cwd, None);
                assert_eq!(pane, None);
            }
            other => panic!("unexpected variant: {other:?}"),
        }
    }

    #[test]
    fn round_trip_cli_spawn() {
        for pane in [Some(7), None] {
            let msg = ClientMessage::CliSpawn {
                session: "main".into(),
                placement: CliPlacement::NewTab,
                argv: vec!["echo".into(), "hi".into()],
                cwd: Some("/tmp".into()),
                pane,
            };
            let encoded = encode_message(&msg).unwrap();
            let len = decode_message_length(encoded[..4].try_into().unwrap());
            let decoded: ClientMessage = serde_json::from_slice(&encoded[4..4 + len]).unwrap();
            match decoded {
                ClientMessage::CliSpawn {
                    session,
                    placement,
                    argv,
                    cwd,
                    pane: decoded_pane,
                } => {
                    assert_eq!(session, "main");
                    assert_eq!(placement, CliPlacement::NewTab);
                    assert_eq!(argv, vec!["echo".to_string(), "hi".to_string()]);
                    assert_eq!(cwd.as_deref(), Some("/tmp"));
                    assert_eq!(decoded_pane, pane);
                }
                other => panic!("unexpected variant: {other:?}"),
            }
        }
    }

    #[test]
    fn round_trip_mouse_drag() {
        let msg = ClientMessage::MouseDrag {
            start_x: 5,
            start_y: 3,
            end_x: 20,
            end_y: 7,
            is_final: false,
            pane_id: None,
            popup: false,
        };
        let encoded = encode_message(&msg).unwrap();
        let len = decode_message_length(encoded[..4].try_into().unwrap());
        let decoded: ClientMessage = serde_json::from_slice(&encoded[4..4 + len]).unwrap();
        match decoded {
            ClientMessage::MouseDrag {
                start_x,
                start_y,
                end_x,
                end_y,
                is_final,
                ..
            } => {
                assert_eq!(start_x, 5);
                assert_eq!(start_y, 3);
                assert_eq!(end_x, 20);
                assert_eq!(end_y, 7);
                assert!(!is_final);
            }
            other => panic!("unexpected variant: {other:?}"),
        }
    }

    #[test]
    fn round_trip_list_session_tree() {
        let msg = ClientMessage::ListSessionTree;
        let encoded = encode_message(&msg).unwrap();
        let len = decode_message_length(encoded[..4].try_into().unwrap());
        let decoded: ClientMessage = serde_json::from_slice(&encoded[4..4 + len]).unwrap();
        assert!(matches!(decoded, ClientMessage::ListSessionTree));
    }

    #[test]
    fn round_trip_subscribe_session_tree() {
        for msg in [
            ClientMessage::SubscribeSessionTree,
            ClientMessage::UnsubscribeSessionTree,
        ] {
            let encoded = encode_message(&msg).unwrap();
            let len = decode_message_length(encoded[..4].try_into().unwrap());
            let decoded: ClientMessage = serde_json::from_slice(&encoded[4..4 + len]).unwrap();
            match (&msg, &decoded) {
                (ClientMessage::SubscribeSessionTree, ClientMessage::SubscribeSessionTree) => {}
                (ClientMessage::UnsubscribeSessionTree, ClientMessage::UnsubscribeSessionTree) => {}
                _ => panic!("round trip changed the variant: {decoded:?}"),
            }
        }
    }

    /// Both new variants are unit variants, so they ride the wire as bare
    /// JSON strings -- the shape the frame harness sends.
    #[test]
    fn subscribe_session_tree_is_a_bare_string_on_the_wire() {
        assert_eq!(
            serde_json::to_string(&ClientMessage::SubscribeSessionTree).unwrap(),
            "\"SubscribeSessionTree\""
        );
        assert_eq!(
            serde_json::to_string(&ClientMessage::UnsubscribeSessionTree).unwrap(),
            "\"UnsubscribeSessionTree\""
        );
    }

    #[test]
    fn round_trip_session_tree() {
        let msg = ServerMessage::SessionTree {
            folders: vec![FolderTreeEntry {
                name: "work".to_string(),
                sessions: vec![SessionTreeEntry {
                    name: "proj".to_string(),
                    tabs: vec![TabTreeEntry {
                        is_active: true,
                        id: 1,
                        name: "Tab 1".to_string(),
                        panes: vec![PaneTreeEntry {
                            cwd: None,
                            id: 10,
                            name: "zsh".to_string(),
                            is_focused: true,
                        }],
                    }],
                    client_count: 1,
                    is_current: true,
                }],
            }],
            unfiled: vec![SessionTreeEntry {
                name: "scratch".to_string(),
                tabs: vec![],
                client_count: 0,
                is_current: false,
            }],
            dormant: vec!["saved-a".to_string()],
            dormant_panes: vec![4, 5],
            state_id: Some("ab".into()),
        };
        let encoded = encode_message(&msg).unwrap();
        let len = decode_message_length(encoded[..4].try_into().unwrap());
        let decoded: ServerMessage = serde_json::from_slice(&encoded[4..4 + len]).unwrap();
        match decoded {
            ServerMessage::SessionTree {
                folders,
                unfiled,
                dormant,
                dormant_panes,
                state_id,
            } => {
                assert_eq!(dormant_panes, vec![4, 5]);
                assert_eq!(state_id.as_deref(), Some("ab"));
                assert_eq!(folders.len(), 1);
                assert_eq!(folders[0].name, "work");
                assert_eq!(folders[0].sessions[0].name, "proj");
                assert!(folders[0].sessions[0].is_current);
                assert_eq!(unfiled.len(), 1);
                assert_eq!(unfiled[0].name, "scratch");
                assert_eq!(dormant, vec!["saved-a".to_string()]);
            }
            other => panic!("unexpected variant: {other:?}"),
        }
    }

    #[test]
    fn round_trip_session_switch_tab() {
        let msg = ClientMessage::Command(RemuxCommand::SessionSwitchTab {
            session: "main".to_string(),
            tab_index: 2,
        });
        let encoded = encode_message(&msg).unwrap();
        let len = decode_message_length(encoded[..4].try_into().unwrap());
        let decoded: ClientMessage = serde_json::from_slice(&encoded[4..4 + len]).unwrap();
        match decoded {
            ClientMessage::Command(RemuxCommand::SessionSwitchTab { session, tab_index }) => {
                assert_eq!(session, "main");
                assert_eq!(tab_index, 2);
            }
            other => panic!("unexpected variant: {other:?}"),
        }
    }

    #[test]
    fn round_trip_session_switch_pane() {
        let msg = ClientMessage::Command(RemuxCommand::SessionSwitchPane {
            session: "dev".to_string(),
            tab_index: 0,
            pane_id: 42,
            hide_popup: true,
        });
        let encoded = encode_message(&msg).unwrap();
        let len = decode_message_length(encoded[..4].try_into().unwrap());
        let decoded: ClientMessage = serde_json::from_slice(&encoded[4..4 + len]).unwrap();
        match decoded {
            ClientMessage::Command(RemuxCommand::SessionSwitchPane {
                session,
                tab_index,
                pane_id,
                hide_popup,
            }) => {
                assert_eq!(session, "dev");
                assert_eq!(tab_index, 0);
                assert_eq!(pane_id, 42);
                assert!(hide_popup);
            }
            other => panic!("unexpected variant: {other:?}"),
        }
    }

    #[test]
    fn session_switch_pane_without_hide_popup_decodes_as_false() {
        let body =
            r#"{"Command":{"SessionSwitchPane":{"session":"dev","tab_index":1,"pane_id":7}}}"#;
        match serde_json::from_str::<ClientMessage>(body).unwrap() {
            ClientMessage::Command(RemuxCommand::SessionSwitchPane {
                hide_popup,
                pane_id,
                ..
            }) => {
                assert_eq!(pane_id, 7);
                assert!(!hide_popup);
            }
            other => panic!("unexpected variant: {other:?}"),
        }
    }

    #[test]
    fn build_version_has_git_suffix() {
        let v = build_version();
        // The version carries a "+<build-id>" suffix so rebuilds are distinguishable.
        assert!(v.contains('+'), "build_version must contain '+': {v}");
        let suffix = v.split_once('+').map(|(_, s)| s).unwrap_or("");
        assert!(
            !suffix.is_empty(),
            "build id after '+' must be non-empty: {v}"
        );
    }

    /// The exact scenario reported from 10.0.0.2: `cargo install --force --git
    /// … --branch feat/sidebar-plugins` at the same commit as this tree, whose
    /// checkout cargo dirties by touching `Cargo.lock`. These two stamps MUST
    /// compare equal or the session manager cries skew for ever.
    ///
    /// Fixed strings, never `build_version()`: that function's dirtiness depends
    /// on the state of the working tree the test happens to run in, which would
    /// make this pass or fail for reasons that have nothing to do with the code.
    #[test]
    fn a_dirty_install_of_the_same_commit_is_not_a_mismatch() {
        assert!(stamps_match("0.1.0+0f954b2", "0.1.0+0f954b2-dirty"));
        assert!(stamps_match("0.1.0+0f954b2-dirty", "0.1.0+0f954b2"));
        assert!(stamps_match("0.1.0+0f954b2-dirty", "0.1.0+0f954b2-dirty"));
        assert!(stamps_match("0.1.0+0f954b2", "0.1.0+0f954b2"));
    }

    /// The check must still DO something: a real skew is a different hash, and
    /// stripping `-dirty` must not turn that into a match.
    #[test]
    fn a_different_commit_is_still_a_mismatch() {
        assert!(!stamps_match("0.1.0+0f954b2", "0.1.0+e47397d"));
        assert!(!stamps_match("0.1.0+0f954b2-dirty", "0.1.0+e47397d-dirty"));
        assert!(!stamps_match("0.1.0+0f954b2", "0.1.0+e47397d-dirty"));
        // A different crate version at the same hash is a mismatch too.
        assert!(!stamps_match("0.1.0+0f954b2", "0.2.0+0f954b2"));
        // "-dirty" is stripped as a SUFFIX, not searched for: a hash that
        // merely contains the word is left alone.
        assert!(!stamps_match("0.1.0+0f954b2", "0.1.0+0f954b2-dirtyx"));
    }

    #[test]
    fn round_trip_hello_welcome() {
        let hello = Hello {
            protocol_version: PROTOCOL_VERSION,
            remux_version: "1.2.3".into(),
        };
        let encoded = encode_message(&hello).unwrap();
        let len = decode_message_length(encoded[..4].try_into().unwrap());
        let decoded: Hello = serde_json::from_slice(&encoded[4..4 + len]).unwrap();
        assert_eq!(decoded.protocol_version, PROTOCOL_VERSION);
        assert_eq!(decoded.remux_version, "1.2.3");

        let welcome = Welcome {
            protocol_version: PROTOCOL_VERSION,
            remux_version: "1.2.3".into(),
        };
        let encoded = encode_message(&welcome).unwrap();
        let len = decode_message_length(encoded[..4].try_into().unwrap());
        let decoded: Welcome = serde_json::from_slice(&encoded[4..4 + len]).unwrap();
        assert_eq!(decoded.protocol_version, PROTOCOL_VERSION);
    }

    #[test]
    fn round_trip_view_intents() {
        use crate::server::layout::FocusDirection;
        let cases = vec![
            ClientMessage::ViewCreate { name: "V1".into() },
            ClientMessage::ViewDelete { id: 7 },
            ClientMessage::ViewRename {
                id: 7,
                name: "V2".into(),
            },
            ClientMessage::ViewAddCells {
                id: 7,
                cells: vec![
                    (ConnDescriptor::Local, 3),
                    (ConnDescriptor::Remote("box".into()), 9),
                ],
                remote_state_ids: [("box".to_string(), "ab".to_string())].into(),
            },
            ClientMessage::ViewRemoveCell { id: 7, cell_id: 2 },
            ClientMessage::ViewSetFocus { id: 7, cell_id: 2 },
            ClientMessage::ViewCycleLayout { id: 7 },
            ClientMessage::ListViewLayouts { request: 3, id: 7 },
            ClientMessage::ViewSetLayout {
                id: 7,
                name: "rows".into(),
            },
            ClientMessage::ViewToggleZoom {
                id: 7,
                mode: Some(crate::config::ZoomMode::Float),
            },
            ClientMessage::ViewReleaseFloat { id: 7 },
            ClientMessage::ViewCellsVerified {
                id: 7,
                live: vec![1],
                dormant: vec![2],
                gone: vec![3, 4],
            },
            ClientMessage::ViewSetMaster { id: 7 },
            ClientMessage::ViewResizeCell {
                id: 7,
                cell_id: 2,
                dir: FocusDirection::Right,
                amount: 5,
            },
            ClientMessage::ViewSetSplitRatio {
                id: 7,
                path: vec![true, false],
                direction: crate::server::layout::Direction::Horizontal,
                first_cells: vec![3],
                second_cells: vec![1, 2],
                ratio: 0.25,
            },
            ClientMessage::ViewMoveCell {
                id: 7,
                cell_id: 2,
                dir: FocusDirection::Down,
            },
            ClientMessage::ViewStackCell {
                id: 7,
                cell_id: 2,
                target: 4,
            },
            ClientMessage::ViewUnstackCell {
                id: 7,
                cell_id: 2,
                dir: FocusDirection::Left,
            },
        ];
        for msg in cases {
            let encoded = encode_message(&msg).unwrap();
            let len = decode_message_length(encoded[..4].try_into().unwrap());
            let decoded: ClientMessage = serde_json::from_slice(&encoded[4..4 + len]).unwrap();
            // Compare via debug string (ClientMessage isn't PartialEq).
            assert_eq!(format!("{decoded:?}"), format!("{msg:?}"));
        }
    }

    #[test]
    fn round_trip_view_list() {
        let msg = ServerMessage::ViewList {
            views: vec![ViewInfo {
                id: 1,
                name: "V1".into(),
                cells: vec![CellInfo {
                    id: 4,
                    conn: ConnDescriptor::Local,
                    pane_id: 12,
                    pending: Some(CellPending::Dormant),
                    origin: Some("ab".into()),
                }],
                layout: crate::server::layout::LayoutMode::Grid(crate::server::layout::GridLayout),
                custom_tree: None,
                focused: 0,
                zoomed: true,
                zoom_mode: crate::config::ZoomMode::Float,
                float_pct: (60, 50),
            }],
        };
        let encoded = encode_message(&msg).unwrap();
        let len = decode_message_length(encoded[..4].try_into().unwrap());
        let decoded: ServerMessage = serde_json::from_slice(&encoded[4..4 + len]).unwrap();
        match decoded {
            ServerMessage::ViewList { views } => {
                assert_eq!(views.len(), 1);
                assert_eq!(views[0].name, "V1");
                assert_eq!(views[0].cells.len(), 1);
                assert_eq!(views[0].cells[0].id, 4);
                assert_eq!(views[0].cells[0].pane_id, 12);
                assert_eq!(views[0].cells[0].conn, ConnDescriptor::Local);
                assert_eq!(views[0].cells[0].pending, Some(CellPending::Dormant));
                assert_eq!(views[0].layout.name(), "grid");
            }
            other => panic!("unexpected variant: {other:?}"),
        }
    }

    #[test]
    fn round_trip_view_created() {
        let msg = ServerMessage::ViewCreated { id: 42 };
        let encoded = encode_message(&msg).unwrap();
        let len = decode_message_length(encoded[..4].try_into().unwrap());
        let decoded: ServerMessage = serde_json::from_slice(&encoded[4..4 + len]).unwrap();
        assert!(matches!(decoded, ServerMessage::ViewCreated { id: 42 }));
    }

    #[test]
    fn round_trip_copy_to_clipboard() {
        let msg = ServerMessage::CopyToClipboard {
            data: "hello world".to_string(),
        };
        let encoded = encode_message(&msg).unwrap();
        let len = decode_message_length(encoded[..4].try_into().unwrap());
        let decoded: ServerMessage = serde_json::from_slice(&encoded[4..4 + len]).unwrap();
        match decoded {
            ServerMessage::CopyToClipboard { data } => {
                assert_eq!(data, "hello world");
            }
            other => panic!("unexpected variant: {other:?}"),
        }
    }

    // -- Action registry -------------------------------------------------------

    /// Classify every `RemuxCommand` variant: either it is bindable (and the
    /// registry name it is reached by) or it is a deliberate exclusion.
    ///
    /// The match has NO wildcard arm on purpose. Adding a `RemuxCommand`
    /// variant fails to compile here until someone decides which it is -- the
    /// compile-time half of the anti-drift guarantee (the runtime half lives in
    /// `config::keybindings::tests::every_registry_entry_resolves`).
    fn registry_name(cmd: &RemuxCommand) -> Option<&'static str> {
        match cmd {
            RemuxCommand::TabNew => Some("TabNew"),
            RemuxCommand::TabClose => Some("TabClose"),
            RemuxCommand::TabRename(_) => Some("TabRename"),
            RemuxCommand::TabGoto(_) => Some("TabGoto"),
            RemuxCommand::TabNext => Some("TabNext"),
            RemuxCommand::TabPrev => Some("TabPrev"),
            RemuxCommand::TabMove(_) => Some("TabMove"),
            RemuxCommand::TabMoveBy(_) => Some("TabMoveBy"),
            RemuxCommand::PaneNew => Some("PaneNew"),
            RemuxCommand::PaneClose => Some("PaneClose"),
            RemuxCommand::PaneSplitVertical => Some("PaneSplitVertical"),
            RemuxCommand::PaneSplitHorizontal => Some("PaneSplitHorizontal"),
            RemuxCommand::PaneFocusLeft => Some("PaneFocusLeft"),
            RemuxCommand::PaneFocusRight => Some("PaneFocusRight"),
            RemuxCommand::PaneFocusUp => Some("PaneFocusUp"),
            RemuxCommand::PaneFocusDown => Some("PaneFocusDown"),
            RemuxCommand::PaneStackAdd => Some("PaneStackAdd"),
            RemuxCommand::PaneStackNext => Some("PaneStackNext"),
            RemuxCommand::PaneStackPrev => Some("PaneStackPrev"),
            RemuxCommand::PaneMoveLeft => Some("PaneMoveLeft"),
            RemuxCommand::PaneMoveRight => Some("PaneMoveRight"),
            RemuxCommand::PaneMoveUp => Some("PaneMoveUp"),
            RemuxCommand::PaneMoveDown => Some("PaneMoveDown"),
            RemuxCommand::PaneStackIntoLeft => Some("PaneStackIntoLeft"),
            RemuxCommand::PaneStackIntoRight => Some("PaneStackIntoRight"),
            RemuxCommand::PaneStackIntoUp => Some("PaneStackIntoUp"),
            RemuxCommand::PaneStackIntoDown => Some("PaneStackIntoDown"),
            RemuxCommand::PaneUnstackLeft => Some("PaneUnstackLeft"),
            RemuxCommand::PaneUnstackRight => Some("PaneUnstackRight"),
            RemuxCommand::PaneUnstackUp => Some("PaneUnstackUp"),
            RemuxCommand::PaneUnstackDown => Some("PaneUnstackDown"),
            RemuxCommand::PaneRename(_) => Some("PaneRename"),
            RemuxCommand::PaneToggleZoom => Some("PaneToggleZoom"),
            RemuxCommand::PaneToggleZoomFullscreen => Some("PaneToggleZoomFullscreen"),
            RemuxCommand::PaneToggleZoomFloat => Some("PaneToggleZoomFloat"),
            RemuxCommand::PaneMenu => Some("PaneMenu"),
            RemuxCommand::PaneClear => Some("PaneClear"),
            RemuxCommand::PaneClearScrollback => Some("PaneClearScrollback"),
            RemuxCommand::PopupToggle(_) => Some("PopupToggle"),
            RemuxCommand::ResizeLeft(_) => Some("ResizeLeft"),
            RemuxCommand::ResizeRight(_) => Some("ResizeRight"),
            RemuxCommand::ResizeUp(_) => Some("ResizeUp"),
            RemuxCommand::ResizeDown(_) => Some("ResizeDown"),
            RemuxCommand::SessionNew { .. } => Some("SessionNew"),
            RemuxCommand::SessionDetach => Some("SessionDetach"),
            RemuxCommand::SessionRename(_) => Some("SessionRename"),
            RemuxCommand::SessionList => Some("SessionList"),
            RemuxCommand::SessionSave => Some("SessionSave"),
            RemuxCommand::SessionSwitchLast => Some("SessionSwitchLast"),
            RemuxCommand::SessionMoveToFolder => Some("SessionMoveToFolder"),
            RemuxCommand::FolderNew(_) => Some("FolderNew"),
            RemuxCommand::FolderDelete(_) => Some("FolderDelete"),
            RemuxCommand::FolderList => Some("FolderList"),
            RemuxCommand::FolderMoveSession { .. } => Some("FolderMoveSession"),
            RemuxCommand::BufferEditInEditor => Some("BufferEditInEditor"),
            RemuxCommand::OpenSessionManager => Some("OpenSessionManager"),
            RemuxCommand::RemoteConnect(_) => Some("RemoteConnect"),
            RemuxCommand::RemoteDisconnect(_) => Some("RemoteDisconnect"),
            RemuxCommand::ToggleStyle => Some("ToggleStyle"),
            RemuxCommand::LayoutNext => Some("LayoutNext"),
            RemuxCommand::LayoutSet(_) => Some("LayoutSet"),
            RemuxCommand::SetMaster => Some("SetMaster"),
            RemuxCommand::EnterNormal => Some("EnterNormal"),
            RemuxCommand::EnterCommandMode => Some("EnterCommandMode"),
            RemuxCommand::EnterVisualMode => Some("EnterVisualMode"),
            RemuxCommand::EnterSearchMode => Some("EnterSearchMode"),
            RemuxCommand::SendKey(_) => Some("SendKey"),

            // Deliberate exclusions: explicit-target commands the session
            // manager issues internally. A binding string cannot supply their
            // structural arguments, so they are not bindable.
            RemuxCommand::SessionSwitchTab { .. }
            | RemuxCommand::SessionSwitchPane { .. }
            | RemuxCommand::TabCloseByIndex { .. }
            | RemuxCommand::TabCloseById { .. }
            | RemuxCommand::TabRenameById { .. }
            | RemuxCommand::OnPane { .. }
            | RemuxCommand::OnTab { .. }
            | RemuxCommand::PaneEnsureZoom
            | RemuxCommand::SessionRenameByName { .. }
            | RemuxCommand::FolderRename { .. }
            | RemuxCommand::TabNewInSession { .. }
            | RemuxCommand::TabRenameByIndex { .. }
            | RemuxCommand::PaneNewInTab { .. }
            | RemuxCommand::PaneCloseById { .. }
            | RemuxCommand::PaneRenameById { .. }
            | RemuxCommand::TabMoveByIndex { .. }
            | RemuxCommand::PaneMoveToTabTarget { .. }
            | RemuxCommand::TabMoveToSession { .. } => None,
        }
    }

    /// Every server entry in the registry builds the command that classifies
    /// back to that same entry -- the registry and the enum agree on names.
    #[test]
    fn registry_server_entries_match_their_command_variant() {
        for spec in action_specs().iter().filter(|s| s.client.is_none()) {
            let input = match spec.sample_args {
                Some(args) => format!("{} {}", spec.name, args),
                None => spec.name.to_string(),
            };
            let cmd = match crate::config::keybindings::resolve_action(&input) {
                Some(Action::Server(cmd)) => cmd,
                other => panic!("registry entry '{}' resolved to {other:?}", spec.name),
            };
            assert_eq!(
                registry_name(&cmd),
                Some(spec.name),
                "registry entry '{}' builds a command classified elsewhere",
                spec.name
            );
        }
    }

    fn decode_client(msg: &ClientMessage) -> ClientMessage {
        let encoded = encode_message(msg).unwrap();
        let len = decode_message_length(encoded[..4].try_into().unwrap());
        serde_json::from_slice(&encoded[4..4 + len]).unwrap()
    }

    /// A split ratio is checked against the cells on each side of the split,
    /// so a message without them is not a request the server can verify.
    #[test]
    fn a_split_ratio_without_its_cells_does_not_decode() {
        let bare = r#"{"ViewSetSplitRatio":{"id":1,"path":[],"direction":"Vertical","ratio":0.5}}"#;
        assert!(serde_json::from_str::<ClientMessage>(bare).is_err());
        let full = r#"{"ViewSetSplitRatio":{"id":1,"path":[true],"direction":"Vertical",
            "first_cells":[2],"second_cells":[3,4],"ratio":0.5}}"#;
        let Ok(ClientMessage::ViewSetSplitRatio {
            path,
            first_cells,
            second_cells,
            ..
        }) = serde_json::from_str::<ClientMessage>(full)
        else {
            panic!("a full split ratio decodes");
        };
        assert_eq!(
            (path, first_cells, second_cells),
            (vec![true], vec![2], vec![3, 4])
        );
    }

    /// A peer on 23 drops the `mode` of a `ViewToggleZoom` without an error,
    /// a peer on 24 cannot decode `TabMoveToSession`, a peer on 25 cannot
    /// decode the pane clears, a peer on 26 cannot decode
    /// `ViewCellsVerified`, and a peer on 27 has no mirror pin, so it would
    /// deliver mirrored `Input` to one pane, and a peer on 28 drops a
    /// `SessionSwitchPane`'s `hide_popup`, and a peer on 29 cannot decode
    /// `PaneMenu` and drops a `RightClick`'s `force_menu`, and a peer on 30 or
    /// below cannot decode `ViewSetSplitRatio`, and a peer on 31 drops a
    /// `RightClick`'s `pane_id`, and a peer on 32 cannot decode
    /// `SubscribeQuota`, and a peer on 33 cannot decode `ViewStackCell`, and a
    /// peer on 34 drops a View layout's `position`. The handshake has to refuse
    /// each pairing.
    #[test]
    fn protocol_version_is_35_for_the_side_master_layouts() {
        assert_eq!(PROTOCOL_VERSION, 35);
    }

    #[test]
    fn the_quota_messages_round_trip() {
        for msg in [
            ClientMessage::SubscribeQuota,
            ClientMessage::UnsubscribeQuota,
            ClientMessage::RefreshQuota,
        ] {
            let json = serde_json::to_string(&msg).unwrap();
            let back: ClientMessage = serde_json::from_str(&json).unwrap();
            assert_eq!(format!("{back:?}"), format!("{msg:?}"));
        }
        let provider = |state| ProviderQuota {
            name: "Claude".into(),
            plan: Some("max".into()),
            state,
            windows: vec![QuotaWindow {
                label: "5h".into(),
                used_percent: 31,
                resets_in_ms: Some(1000),
            }],
            age_ms: None,
        };
        let sent: Vec<ProviderQuota> = [
            QuotaState::Loading,
            QuotaState::Ready,
            QuotaState::NotInstalled,
            QuotaState::SignedOut,
            QuotaState::Failed(QuotaError::Timeout),
            QuotaState::Failed(QuotaError::Exited),
            QuotaState::Failed(QuotaError::Unreadable),
        ]
        .into_iter()
        .map(provider)
        .collect();
        let msg = ServerMessage::QuotaReport {
            providers: sent.clone(),
        };
        assert!(msg.is_push());
        match serde_json::from_str(&serde_json::to_string(&msg).unwrap()).unwrap() {
            ServerMessage::QuotaReport { providers } => assert_eq!(providers, sent),
            other => panic!("decoded {}", other.variant_name()),
        }
    }

    #[test]
    fn bracketed_paste_wraps_and_strips_the_markers_from_the_text() {
        assert_eq!(
            bracketed_paste(b"a\x1b[201~b\x1b[200~c", true),
            b"\x1b[200~abc\x1b[201~".to_vec()
        );
    }

    #[test]
    fn bracketed_paste_strips_a_marker_that_stripping_reassembles() {
        assert_eq!(
            bracketed_paste(b"x\x1b[20\x1b[201~1~y", true),
            b"\x1b[200~xy\x1b[201~".to_vec()
        );
    }

    #[test]
    fn bracketed_paste_strips_a_large_adversarial_paste_in_linear_time() {
        let mut text = Vec::new();
        for _ in 0..(1 << 20) / 12 {
            text.extend_from_slice(b"\x1b[200~\x1b[201~");
        }
        text.extend_from_slice(b"ok");
        let start = std::time::Instant::now();
        let out = bracketed_paste(&text, true);
        let took = start.elapsed();
        assert_eq!(out, b"\x1b[200~ok\x1b[201~".to_vec());
        assert!(took < std::time::Duration::from_secs(5), "took {took:?}");
    }

    #[test]
    fn bracketed_paste_strips_a_large_reassembling_paste_in_linear_time() {
        // Each unit hides one marker inside another: removing the inner one
        // reassembles the outer.
        let mut text = Vec::new();
        for _ in 0..(1 << 20) / 14 {
            text.extend_from_slice(b"\x1b[20\x1b[201~1~");
        }
        text.extend_from_slice(b"ok");
        let start = std::time::Instant::now();
        let out = bracketed_paste(&text, true);
        let took = start.elapsed();
        let body = &out[6..out.len() - 6];
        assert_eq!(body, b"ok");
        assert!(
            !body
                .windows(6)
                .any(|w| w == b"\x1b[200~" || w == b"\x1b[201~"),
            "a marker survived"
        );
        // Generous, so a loaded parallel debug run cannot flake it; the
        // quadratic strip it guards against took over a minute here.
        assert!(took < std::time::Duration::from_secs(5), "took {took:?}");
    }

    #[test]
    fn bracketed_paste_leaves_an_unwrapped_paste_as_it_is() {
        assert_eq!(
            bracketed_paste(b"a\x1b[201~b", false),
            b"a\x1b[201~b".to_vec()
        );
    }

    #[test]
    fn bracketed_paste_strips_the_c1_markers_too() {
        assert_eq!(
            bracketed_paste(b"a\x9b201~b\xc2\x9b200~c\x9b200~d", true),
            b"\x1b[200~abcd\x1b[201~".to_vec()
        );
        assert_eq!(
            bracketed_paste(b"a\x9b201~b", false),
            b"a\x9b201~b".to_vec()
        );
    }

    #[test]
    fn set_mirror_round_trips_with_its_seq_and_tab() {
        let msg = decode_client(&ClientMessage::SetMirror {
            on: true,
            seq: 7,
            expect_tab: Some(3),
        });
        assert!(matches!(
            msg,
            ClientMessage::SetMirror {
                on: true,
                seq: 7,
                expect_tab: Some(3)
            }
        ));
        let wire: ClientMessage =
            serde_json::from_str(r#"{"SetMirror":{"on":false,"seq":3}}"#).unwrap();
        assert!(matches!(
            wire,
            ClientMessage::SetMirror {
                on: false,
                seq: 3,
                expect_tab: None
            }
        ));
    }

    #[test]
    fn mirror_state_round_trips_with_its_seq() {
        let msg = ServerMessage::MirrorState { on: false, seq: 9 };
        let encoded = encode_message(&msg).unwrap();
        let len = decode_message_length(encoded[..4].try_into().unwrap());
        let decoded: ServerMessage = serde_json::from_slice(&encoded[4..4 + len]).unwrap();
        assert!(matches!(
            decoded,
            ServerMessage::MirrorState { on: false, seq: 9 }
        ));
        assert_eq!(decoded.variant_name(), "MirrorState");
        assert!(decoded.is_push());
    }

    #[test]
    fn a_view_toggle_zoom_with_no_mode_leaves_it_to_the_server() {
        let msg: ClientMessage = serde_json::from_str(r#"{"ViewToggleZoom":{"id":3}}"#).unwrap();
        assert!(matches!(
            msg,
            ClientMessage::ViewToggleZoom { id: 3, mode: None }
        ));
    }

    #[test]
    fn agent_session_decodes_with_only_agent_and_reference() {
        let msg: ClientMessage =
            serde_json::from_str(r#"{"AgentSession":{"agent":"claude","reference":{"Id":"abc"}}}"#)
                .unwrap();
        match msg {
            ClientMessage::AgentSession {
                agent,
                reference,
                source: None,
                pane: None,
                pane_hint: None,
            } => {
                assert_eq!(agent, "claude");
                assert_eq!(reference, AgentSessionRef::Id("abc".into()));
            }
            other => panic!("decoded as {other:?}"),
        }
        let reply = serde_json::to_string(&ServerMessage::AgentSessionStored {
            pane: 3,
            outcome: AgentSessionOutcome::Unchanged,
        })
        .unwrap();
        assert_eq!(
            reply,
            r#"{"AgentSessionStored":{"pane":3,"outcome":"Unchanged"}}"#
        );
    }

    #[test]
    fn right_click_and_context_menu_round_trip() {
        match decode_client(&ClientMessage::RightClick {
            x: 4,
            y: 9,
            release: true,
            popup: false,
            force_menu: true,
            pane_id: Some(12),
        }) {
            ClientMessage::RightClick {
                x,
                y,
                release,
                popup,
                force_menu,
                pane_id,
            } => assert_eq!(
                (x, y, release, popup, force_menu, pane_id),
                (4, 9, true, false, true, Some(12))
            ),
            other => panic!("unexpected variant: {other:?}"),
        }
        let legacy = br#"{"RightClick":{"x":1,"y":2,"release":false}}"#;
        match serde_json::from_slice::<ClientMessage>(legacy).unwrap() {
            ClientMessage::RightClick {
                popup,
                force_menu,
                pane_id,
                ..
            } => assert!(!popup && !force_menu && pane_id.is_none()),
            other => panic!("unexpected variant: {other:?}"),
        }
        let unclaimed = ServerMessage::PaneRightUnclaimed {
            pane_id: 5,
            x: 2,
            y: 7,
        };
        assert!(!unclaimed.is_push());
        let encoded = encode_message(&unclaimed).unwrap();
        let len = decode_message_length(encoded[..4].try_into().unwrap());
        match serde_json::from_slice::<ServerMessage>(&encoded[4..4 + len]).unwrap() {
            ServerMessage::PaneRightUnclaimed { pane_id, x, y } => {
                assert_eq!((pane_id, x, y), (5, 2, 7))
            }
            other => panic!("unexpected variant: {other:?}"),
        }
        let menu = ServerMessage::ContextMenu {
            x: 3,
            y: 4,
            target: ContextTarget::Pane {
                pane_id: 7,
                zoomed: true,
                zoom_mode: crate::config::ZoomMode::Float,
                monocle: false,
                alone_in_tab: true,
            },
        };
        let encoded = encode_message(&menu).unwrap();
        let len = decode_message_length(encoded[..4].try_into().unwrap());
        match serde_json::from_slice::<ServerMessage>(&encoded[4..4 + len]).unwrap() {
            ServerMessage::ContextMenu { x, y, target } => {
                assert_eq!((x, y), (3, 4));
                assert!(matches!(
                    target,
                    ContextTarget::Pane {
                        pane_id: 7,
                        zoomed: true,
                        ..
                    }
                ));
            }
            other => panic!("unexpected variant: {other:?}"),
        }
    }

    #[test]
    fn a_pane_menu_target_from_an_older_server_is_not_alone_in_its_tab() {
        let legacy = br#"{"ContextMenu":{"x":1,"y":2,"target":{"Pane":{"pane_id":7,"zoomed":false,"zoom_mode":"fullscreen","monocle":false}}}}"#;
        match serde_json::from_slice::<ServerMessage>(legacy).unwrap() {
            ServerMessage::ContextMenu {
                target: ContextTarget::Pane { alone_in_tab, .. },
                ..
            } => assert!(!alone_in_tab),
            other => panic!("unexpected variant: {other:?}"),
        }
        let menu = ServerMessage::ContextMenu {
            x: 0,
            y: 0,
            target: ContextTarget::Pane {
                pane_id: 7,
                zoomed: false,
                zoom_mode: crate::config::ZoomMode::Fullscreen,
                monocle: false,
                alone_in_tab: true,
            },
        };
        let encoded = encode_message(&menu).unwrap();
        let len = decode_message_length(encoded[..4].try_into().unwrap());
        assert!(matches!(
            serde_json::from_slice::<ServerMessage>(&encoded[4..4 + len]).unwrap(),
            ServerMessage::ContextMenu {
                target: ContextTarget::Pane {
                    alone_in_tab: true,
                    ..
                },
                ..
            }
        ));
    }

    #[test]
    fn popup_size_round_trips() {
        match decode_client(&ClientMessage::PopupSize {
            cols: 126,
            rows: 35,
        }) {
            ClientMessage::PopupSize { cols, rows } => assert_eq!((cols, rows), (126, 35)),
            other => panic!("unexpected variant: {other:?}"),
        }
    }

    /// The three mouse riders and the frame layer are `#[serde(default)]`, so a
    /// payload from a peer that predates them decodes to `false`/`None`.
    #[test]
    fn popup_riders_default_when_absent() {
        let click = br#"{"MouseClick":{"x":1,"y":2,"pane_id":null,"release":false}}"#;
        match serde_json::from_slice::<ClientMessage>(click).unwrap() {
            ClientMessage::MouseClick { popup, .. } => assert!(!popup),
            other => panic!("unexpected variant: {other:?}"),
        }
        let drag =
            br#"{"MouseDrag":{"start_x":0,"start_y":0,"end_x":1,"end_y":1,"is_final":true}}"#;
        match serde_json::from_slice::<ClientMessage>(drag).unwrap() {
            ClientMessage::MouseDrag { popup, .. } => assert!(!popup),
            other => panic!("unexpected variant: {other:?}"),
        }
        let scroll = br#"{"MouseScroll":{"x":1,"y":2,"up":true}}"#;
        match serde_json::from_slice::<ClientMessage>(scroll).unwrap() {
            ClientMessage::MouseScroll { popup, .. } => assert!(!popup),
            other => panic!("unexpected variant: {other:?}"),
        }
        let full = r#"{"FullRender":{"cells":[],"cursor_x":0,"cursor_y":0,"cursor_visible":true,"cursor_style":0,"focused_pane_rect":null}}"#;
        match serde_json::from_str::<ServerMessage>(full).unwrap() {
            ServerMessage::FullRender {
                popup, live_popups, ..
            } => {
                assert_eq!(popup, None);
                assert!(live_popups.is_empty());
            }
            other => panic!("unexpected variant: {other:?}"),
        }
        let diff = r#"{"RenderDiff":{"changes":[],"cursor_x":0,"cursor_y":0,"cursor_visible":true,"cursor_style":0,"focused_pane_rect":null}}"#;
        match serde_json::from_str::<ServerMessage>(diff).unwrap() {
            ServerMessage::RenderDiff {
                popup, live_popups, ..
            } => {
                assert_eq!(popup, None);
                assert!(live_popups.is_empty());
            }
            other => panic!("unexpected variant: {other:?}"),
        }
    }

    /// The client places the popup, so it forwards `PopupToggle` without the
    /// position its key named.
    #[test]
    fn popup_toggle_round_trips_with_and_without_a_position() {
        for cmd in [
            RemuxCommand::PopupToggle(None),
            RemuxCommand::PopupToggle(Some(crate::config::PopupPosition::Bottom.into())),
        ] {
            let msg = ClientMessage::Command(cmd.clone());
            let json = serde_json::to_string(&msg).unwrap();
            match serde_json::from_str::<ClientMessage>(&json).unwrap() {
                ClientMessage::Command(back) => assert_eq!(back, cmd, "{json}"),
                other => panic!("unexpected variant: {other:?}"),
            }
        }
    }

    #[test]
    fn pane_menu_round_trips_and_is_a_registered_action() {
        let cmd = RemuxCommand::PaneMenu;
        let json = serde_json::to_string(&ClientMessage::Command(cmd.clone())).unwrap();
        assert_eq!(json, r#"{"Command":"PaneMenu"}"#);
        match serde_json::from_str::<ClientMessage>(&json).unwrap() {
            ClientMessage::Command(back) => assert_eq!(back, cmd),
            other => panic!("unexpected variant: {other:?}"),
        }
        assert_eq!(registry_name(&cmd), Some("PaneMenu"));
        let spec = action_specs()
            .iter()
            .find(|spec| spec.name == "PaneMenu")
            .expect("PaneMenu is in the action list");
        assert_eq!(spec.label, Some("menu"));
        assert!(!cmd.returns_to_live_tail("main"));
    }

    #[test]
    fn zoom_commands_round_trip_and_are_registered_actions() {
        for (cmd, name) in [
            (RemuxCommand::PaneToggleZoom, "PaneToggleZoom"),
            (
                RemuxCommand::PaneToggleZoomFullscreen,
                "PaneToggleZoomFullscreen",
            ),
            (RemuxCommand::PaneToggleZoomFloat, "PaneToggleZoomFloat"),
        ] {
            let json = serde_json::to_string(&ClientMessage::Command(cmd.clone())).unwrap();
            match serde_json::from_str::<ClientMessage>(&json).unwrap() {
                ClientMessage::Command(back) => assert_eq!(back, cmd, "{json}"),
                other => panic!("unexpected variant: {other:?}"),
            }
            assert_eq!(registry_name(&cmd), Some(name));
            assert!(
                action_specs().iter().any(|spec| spec.name == name),
                "{name} is in the action list"
            );
        }
    }

    #[test]
    fn popup_mouse_flag_round_trips() {
        let click = ClientMessage::MouseClick {
            x: 3,
            y: 4,
            pane_id: None,
            release: false,
            popup: true,
        };
        match decode_client(&click) {
            ClientMessage::MouseClick { popup, x, y, .. } => assert!(popup && x == 3 && y == 4),
            other => panic!("unexpected variant: {other:?}"),
        }
        let drag = ClientMessage::MouseDrag {
            start_x: 0,
            start_y: 1,
            end_x: 2,
            end_y: 3,
            is_final: false,
            pane_id: None,
            popup: true,
        };
        match decode_client(&drag) {
            ClientMessage::MouseDrag { popup, .. } => assert!(popup),
            other => panic!("unexpected variant: {other:?}"),
        }
        let scroll = ClientMessage::MouseScroll {
            x: 1,
            y: 1,
            up: false,
            popup: true,
        };
        match decode_client(&scroll) {
            ClientMessage::MouseScroll { popup, .. } => assert!(popup),
            other => panic!("unexpected variant: {other:?}"),
        }
    }

    #[test]
    fn popup_cells_round_trip_on_both_frames() {
        let layer = PopupCells {
            pane_id: 7,
            cols: 2,
            rows: 1,
            cursor_x: 1,
            cursor_y: 0,
            cursor_visible: true,
            cursor_style: 2,
            cells: Some(vec![vec![RenderCell::default(), RenderCell::default()]]),
            changes: vec![CellChange {
                x: 0,
                y: 0,
                cell: RenderCell::default(),
            }],
        };
        let full = ServerMessage::FullRender {
            cells: Vec::new(),
            cursor_x: 0,
            cursor_y: 0,
            cursor_visible: false,
            cursor_style: 0,
            focused_pane_rect: None,
            application_cursor_keys: false,
            bracketed_paste: true,
            viewport_top: 0,
            scroll_offset: 0,
            status: None,
            popup: Some(Box::new(layer.clone())),
            live_popups: vec![7],
            float_zoom: false,
        };
        let json = serde_json::to_string(&full).unwrap();
        match serde_json::from_str::<ServerMessage>(&json).unwrap() {
            ServerMessage::FullRender { popup, .. } => assert_eq!(popup.as_deref(), Some(&layer)),
            other => panic!("unexpected variant: {other:?}"),
        }
        let diff = ServerMessage::RenderDiff {
            changes: Vec::new(),
            cursor_x: 0,
            cursor_y: 0,
            cursor_visible: false,
            cursor_style: 0,
            focused_pane_rect: None,
            application_cursor_keys: false,
            bracketed_paste: true,
            viewport_top: 0,
            scroll_offset: 0,
            status: None,
            popup: Some(Box::new(layer.clone())),
            live_popups: vec![7],
            float_zoom: false,
        };
        let json = serde_json::to_string(&diff).unwrap();
        match serde_json::from_str::<ServerMessage>(&json).unwrap() {
            ServerMessage::RenderDiff { popup, .. } => assert_eq!(popup.as_deref(), Some(&layer)),
            other => panic!("unexpected variant: {other:?}"),
        }
    }

    /// Nothing bindable is missing from the registry: a variant classified as
    /// bindable must be listed.
    #[test]
    fn classified_names_are_registry_names() {
        for cmd in [
            RemuxCommand::EnterSearchMode,
            RemuxCommand::PopupToggle(None),
            RemuxCommand::SendKey(vec![1]),
            RemuxCommand::SessionSwitchLast,
        ] {
            let name = registry_name(&cmd).expect("classified as bindable");
            assert!(
                action_spec(name).is_some(),
                "'{name}' is classified as bindable but missing from the registry"
            );
        }
        // ... and an excluded variant stays out of it.
        assert_eq!(
            registry_name(&RemuxCommand::PaneCloseById {
                session: "s".into(),
                pane_id: 1
            }),
            None
        );
    }
}
