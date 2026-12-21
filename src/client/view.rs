//! Client-side "View": a virtual tab whose cells alias real panes.
//!
//! A [`ClientView`] is a purely client-side construct. It does not exist on any
//! server; instead it references a set of real panes (each identified by the
//! connection it lives on plus its [`PaneId`]) and composites the per-pane
//! [`PaneContent`](crate::protocol::ServerMessage::PaneContent) snapshots the
//! server streams for those panes into a single grid. The event loop owns the
//! list of views and feeds fresh snapshots in as they arrive; everything in
//! this module is pure geometry + buffer composition so it can be unit-tested
//! headlessly (no terminal, no sockets). The one exception is
//! [`draw_status_bar`], which takes an already-resolved
//! [`CompositorTheme`](crate::config::theme::CompositorTheme) of `CellColor`s so
//! the bottom bar mirrors the normal (server) status bar.
//!
//! Layout note: a view arranges its cells with the SAME automatic layout engine
//! the server uses ([`LayoutMode`]: Bsp / Master, centred or at either side /
//! Monocle / Grid / Columns / Rows). Each cell is treated as a pseudo-pane
//! whose id is its index, so the engine's `build_tree` and `compute_layout`
//! place the cells; Monocle shows only the focused cell.
//! The bottom row of the terminal is reserved for the view's status bar (see
//! [`cells_area`]), so cell rects never overwrite it.
//!
//! Sizing note: cells render a pane's snapshot clipped and letterboxed into the
//! cell rect, bottom-anchored so the latest output is visible. Every cell the
//! layout SHOWS demands its interior from its source pane, which reflows to fit
//! (via the server's min-across-viewers sizing), so a pane added to a view fits
//! the cell it is given. Cells the layout hides (Monocle's unfocused ones, the
//! other members of a stack, the others under a fullscreen zoom) watch
//! read-only and impose no size demand, so a cell nobody sees never reflows the
//! shared pane. One whose pane a visible cell shows does not subscribe at all,
//! see [`ClientView::is_hidden_alias`]. A float zoom hides nothing: the floated
//! cell demands its box and the others keep demanding their tiles.

use crate::client::context_menu::ViewCellFacts;
use crate::client::registry::ConnId;
use crate::config::theme::CompositorTheme;
use crate::config::{BorderStyle, ZoomMode};
use crate::protocol::{
    CellColor, CellId, CellPending, ClientMessage, ConnDescriptor, PaneId, RemuxCommand,
    RenderCell, ViewId, ViewInfo,
};
use crate::server::compositor::{
    build_top_border_content, draw_right_segments, draw_tmux_dividers, draw_tmux_tab_bar,
    draw_zellij_border, fits_zellij_border, float_zoom_box, pane_content_rect,
    status_right_segments, tab_strip_layout, HitRegions,
};
use crate::server::layout::{
    self, compute_layout, focus_in_direction, Direction, FocusDirection, LayoutMode, LayoutNode,
    Rect, SplitGeom,
};

// ---------------------------------------------------------------------------
// Data types
// ---------------------------------------------------------------------------

/// A snapshot of one pane's rendered screen, as delivered by `PaneContent`.
/// Already a finished cell grid — the client never sees the server's `Screen`.
#[derive(Debug, Clone)]
pub struct PaneSnapshot {
    pub cols: u16,
    pub rows: u16,
    pub cells: Vec<Vec<RenderCell>>,
    /// Source pane's cursor position (clamped into `cols`/`rows`) and
    /// visibility. Only the focused cell renders it.
    pub cursor_x: u16,
    pub cursor_y: u16,
    pub cursor_visible: bool,
    /// The source pane's DECCKM state, used to encode input to a focused cell.
    pub application_cursor_keys: bool,
    /// The source pane's bracketed-paste (2004) state, so a paste into a focused
    /// cell is wrapped only when THAT pane asked for the markers -- the cell is
    /// the pane the bytes reach, and the foreground session's mode says nothing
    /// about it.
    pub bracketed_paste: bool,
    /// Whether the source pane is currently "session-visible" -- shown in the
    /// active tab of at least one attached client, so its real session drives it
    /// at full size. When `true`, the cell renders an "Active in session"
    /// placeholder instead of this (full-size) content, and sends no size demand.
    pub session_visible: bool,
}

/// One cell of a view: a reference to a real pane on a specific connection,
/// plus the most recent snapshot received for it (`None` until the first
/// `PaneContent` arrives).
///
/// A cell has six observable states, distinguished without a separate enum:
/// - **waiting**: `snapshot == None && !exited && !disconnected && unavailable.is_none()` —
///   subscribed but no `PaneContent` has arrived yet (shows `waiting for <title>…`).
/// - **exited**: `exited == true` — the SERVER reported the source pane gone
///   ([`SessionEvent::PaneExited`](crate::protocol::SessionEvent::PaneExited));
///   shows `pane closed`, takes no more input, and is never re-subscribed.
///   Outranks every other state.
/// - **unavailable**: `unavailable == Some(reason)` — this terminal cannot
///   currently reach the cell's source server (a remote it has not connected, or
///   one whose dial failed), so no snapshot can ever arrive; shows `reason`
///   instead of an eternal `waiting…`.
/// - **active-in-session**: latest snapshot's `session_visible == true` — the
///   source pane is shown full-size in its real session, so the cell shows an
///   `● Active in <title>` placeholder instead of the streamed content and sends
///   no size demand (see [`ViewCell::is_session_visible`]).
/// - **live**: `snapshot == Some(_)` and not session-visible — compositing the
///   latest snapshot.
/// - **disconnected**: `disconnected == true` — the source connection dropped
///   (or a send to it failed); shows `disconnected` and takes no more input.
///
/// No state ever renders blank: each has a placeholder or content.
#[derive(Debug, Clone)]
pub struct ViewCell {
    /// Stable, per-view identity for this cell. Phase 2: assigned by the SERVER
    /// (the [`CellId`](crate::protocol::CellId) of the corresponding
    /// [`CellInfo`](crate::protocol::CellInfo)) and mirrored here via
    /// [`ClientView::from_info`]. Used as the pseudo-[`PaneId`] in the layout
    /// tree so that adding or removing cells (which shifts array indices) never
    /// invalidates a persistent `custom_tree`. Everything index-based
    /// (`focused`, `move_focus`, `cell_at`) keeps using the array index; only the
    /// tree keys off `id`.
    pub id: u64,
    pub conn: ConnId,
    pub pane_id: PaneId,
    pub snapshot: Option<PaneSnapshot>,
    /// Set when the source PANE is gone, as reported by the server
    /// ([`SessionEvent::PaneExited`](crate::protocol::SessionEvent::PaneExited)):
    /// its shell exited, or it was closed from somewhere else. Terminal — a
    /// `PaneId` is never reused, so the cell can only ever show `pane closed`
    /// from here on, and it is skipped by the subscribe pass. Distinct from
    /// `disconnected`, which is about the TRANSPORT: a perfectly healthy
    /// connection to a server whose pane died never trips that flag, which is
    /// why such a cell used to sit on `waiting…` forever.
    pub exited: bool,
    /// Set when the cell's source connection is gone (a send failed or the
    /// connection closed). A disconnected cell renders a `disconnected` label
    /// and silently drops keystrokes instead of crashing the client.
    pub disconnected: bool,
    /// Why this terminal cannot reach the cell's source server right now, as a
    /// short label to render in place of the content (`connecting to <name>…`,
    /// `not connected: <name>`). Set by the subscribe pass when the cell's
    /// connection has no open transport — a shared view can name a remote this
    /// particular terminal never connected — and cleared as soon as a
    /// subscription goes out or a `PaneContent` arrives. Without it such a cell
    /// would sit on `waiting…` forever, since no snapshot can ever come.
    pub unavailable: Option<String>,
    /// The server's reason the cell cannot be streamed yet, from the latest
    /// `ViewList`. Never carried from `prev`, because only the server can
    /// clear it. A pending cell is not subscribed and takes no input.
    pub pending: Option<CellPending>,
    /// `session / tab` title for the cell's source pane, learned from
    /// `PaneContent`. `None` until the first snapshot; kept live so a rename on
    /// the source updates the border label. Remote cells are host-prefixed by
    /// the compositor, not here.
    pub title: Option<String>,
}

impl ViewCell {
    /// Whether the cell's source pane is currently session-visible (its latest
    /// snapshot reports it shown full-size in its real session). Such a cell
    /// renders the `● Active in <title>` placeholder, sends no size demand, and
    /// suppresses raw text input to the pane (view-management shortcuts still
    /// act on the view). `false` while `waiting` (no snapshot yet).
    pub fn is_session_visible(&self) -> bool {
        self.snapshot
            .as_ref()
            .map(|s| s.session_visible)
            .unwrap_or(false)
    }
}

/// A client-side virtual tab compositing several panes.
///
/// Phase 2: this is no longer the authoritative model. It is a per-terminal
/// **render/view-model** rebuilt from the server's [`ViewInfo`] snapshot on every
/// `ViewList` broadcast (see [`ClientView::from_info`]). Membership, `layout`,
/// `custom_tree`, `focused` and `zoom` all come FROM the server so every
/// terminal mirrors one shared arrangement; only per-terminal render state (each
/// cell's last [`PaneSnapshot`], title, disconnected flag) and pixel geometry are
/// local. The geometry helpers ([`cell_rects`], the Monocle strip, hit-testing,
/// [`ClientView::move_focus`]) stay here because geometry is per-terminal.
#[derive(Debug, Clone)]
pub struct ClientView {
    /// The server-assigned [`ViewId`] this cache entry mirrors. The client keys
    /// its view cache by this id, routes intents (`ViewSetFocus { id, .. }` …)
    /// with it, and re-resolves which view it is displaying across `ViewList`
    /// rebuilds by it.
    pub id: ViewId,
    pub name: String,
    pub cells: Vec<ViewCell>,
    /// How the cells are arranged. Reuses the server's automatic layout engine
    /// (Bsp / Master, centred or at either side / Monocle / Grid / Columns /
    /// Rows); the server cycles it with [`LayoutMode::next_enabled`], which
    /// never yields Custom. Starts as Grid, or the first enabled layout when
    /// `[layouts]` disables Grid.
    pub layout: LayoutMode,
    /// Index into `cells` of the focused cell. Always clamped to a valid index
    /// (or 0 when there are no cells) by the mutators below.
    pub focused: usize,
    /// A persistent, mutable arrangement of the cells, keyed by cell [`id`](ViewCell::id).
    /// `Some` once the user has manually resized ([`ResizeLeft`](crate::protocol::RemuxCommand::ResizeLeft) …)
    /// or moved ([`PaneMoveLeft`](crate::protocol::RemuxCommand::PaneMoveLeft) …) a
    /// cell; while `Some` the layout name reads `custom` and rects come from this
    /// tree instead of a fresh automatic build. `LayoutNext` resets it to `None`.
    pub custom_tree: Option<LayoutNode>,
    /// How the focused cell is zoomed, `None` when it is not. `Fullscreen` shows
    /// only that cell, filling the whole cell area. `Float` shows it in a box
    /// over the arrangement. Independent of `layout`/`custom_tree`, exactly as
    /// the server's `zoomed_pane` is independent of `layout_mode`.
    pub zoom: Option<ZoomMode>,
    /// The mode a toggle engages: the server's `[zoom] mode`, or the current
    /// one while zoomed.
    pub zoom_mode: ZoomMode,
    /// The server's `(width_pct, height_pct)` for a float's box.
    pub float_pct: (u8, u8),
}

/// Map a wire [`ConnDescriptor`] (as carried in a `ViewInfo` cell) to the
/// client's [`ConnId`]. This is the sync-side half of the descriptor mapping;
/// the reverse (`ConnId → ConnDescriptor`, used when a view-management intent is
/// sent) lives at the intent call sites in `main.rs`.
pub fn conn_from_descriptor(d: &ConnDescriptor) -> ConnId {
    match d {
        ConnDescriptor::Local => ConnId::Local,
        ConnDescriptor::Remote(name) => ConnId::Remote(name.clone()),
    }
}

impl ClientView {
    /// Create an empty view with the given name (Grid layout, no cells).
    /// Test-only: in production a view is only ever built from a server
    /// [`ViewInfo`] via [`ClientView::from_info`].
    #[cfg(test)]
    pub fn new(name: String) -> Self {
        Self {
            id: 0,
            name,
            cells: Vec::new(),
            layout: LayoutMode::Grid(crate::server::layout::GridLayout),
            focused: 0,
            custom_tree: None,
            zoom: None,
            zoom_mode: ZoomMode::Fullscreen,
            float_pct: (90, 90),
        }
    }

    /// Rebuild this per-terminal view-model from a server [`ViewInfo`] snapshot.
    ///
    /// Membership / `layout` / `custom_tree` / `focused` / `zoom` are taken
    /// verbatim from the server (the shared arrangement). Per-terminal render
    /// state — each cell's last [`PaneSnapshot`], learned title, and
    /// exited / disconnected / unavailable flags — is carried over from `prev` (this view's previous cache entry, if
    /// any) so a resync never drops already-streamed content nor flashes
    /// `waiting…`. Render state is matched first by the stable [`ViewCell::id`],
    /// then by `(conn, pane_id)` so a freshly-added cell aliasing an
    /// already-streaming pane shows its content immediately.
    pub fn from_info(info: &ViewInfo, prev: Option<&ClientView>) -> ClientView {
        let cells: Vec<ViewCell> = info
            .cells
            .iter()
            .map(|ci| {
                let conn = conn_from_descriptor(&ci.conn);
                let carried = prev.and_then(|p| {
                    p.cells.iter().find(|c| c.id == ci.id).or_else(|| {
                        p.cells
                            .iter()
                            .find(|c| c.conn == conn && c.pane_id == ci.pane_id)
                    })
                });
                ViewCell {
                    id: ci.id,
                    conn,
                    pane_id: ci.pane_id,
                    snapshot: carried.and_then(|c| c.snapshot.clone()),
                    exited: carried.map(|c| c.exited).unwrap_or(false),
                    disconnected: carried.map(|c| c.disconnected).unwrap_or(false),
                    unavailable: carried.and_then(|c| c.unavailable.clone()),
                    pending: ci.pending,
                    title: carried.and_then(|c| c.title.clone()),
                }
            })
            .collect();
        // Clamp the server's focus index into range (defensive; the server keeps
        // it valid, but an empty view reports 0).
        let focused = if cells.is_empty() {
            0
        } else {
            info.focused.min(cells.len() - 1)
        };
        ClientView {
            id: info.id,
            name: info.name.clone(),
            cells,
            layout: info.layout.clone(),
            focused,
            custom_tree: info.custom_tree.clone(),
            zoom: info.zoomed.then_some(info.zoom_mode),
            zoom_mode: info.zoom_mode,
            float_pct: info.float_pct,
        }
    }

    /// Whether the cells are paged one at a time. A hand arrangement keeps
    /// `layout` as Monocle under a `custom_tree`, which tiles the cells.
    fn is_monocle(&self) -> bool {
        matches!(self.layout, LayoutMode::Monocle(_)) && self.custom_tree.is_none()
    }

    /// The cells of the slot cell `idx` shares with others in a hand
    /// arrangement, in the stack's order, and the position of the shown one.
    /// `None` when it has a slot of its own.
    fn slot_mates(&self, idx: usize) -> Option<(Vec<usize>, usize)> {
        let id = self.cells.get(idx)?.id;
        let (_, ids, active) = layout::find_stack_names(self.custom_tree.as_ref()?, id)?;
        let shown = *ids.get(active)?;
        let members: Vec<usize> = ids.iter().filter_map(|&id| self.index_of_id(id)).collect();
        let active = members.iter().position(|&i| self.cells[i].id == shown)?;
        (members.len() > 1).then_some((members, active))
    }

    /// Whether the focused cell shares a stack, automatic Monocle's included.
    fn in_stack(&self) -> bool {
        layout::stack_of(&view_tree(self), self.focused_id()).is_some_and(|(len, _)| len > 1)
    }

    /// The cell beside the focused one, in the arrangement a zoom covers.
    fn stack_neighbor(&self, dir: FocusDirection, area: Rect) -> Option<CellId> {
        let (tree, inner) = layout_frame(self, area);
        layout::find_neighbor(&tree, inner, self.focused_id(), dir, VIEW_GAP)
    }

    /// The next or previous member of the focused cell's stack, wrapping.
    fn stack_step(&self, next: bool) -> Option<CellId> {
        if !self.in_stack() {
            return None;
        }
        let mut tree = view_tree(self).into_owned();
        let focused = self.focused_id();
        if next {
            tree.stack_next(focused)
        } else {
            tree.stack_prev(focused)
        }
    }

    /// Whether hidden cell `idx` shows the pane of a cell that `rects` places.
    /// The server keeps one size demand per pane and client, so subscribing
    /// the hidden one too would erase the visible one's.
    pub fn is_hidden_alias(&self, rects: &[Option<Rect>], idx: usize) -> bool {
        let placed = |i: usize| rects.get(i).is_some_and(Option::is_some);
        let Some(cell) = self.cells.get(idx).filter(|_| !placed(idx)) else {
            return false;
        };
        self.cells
            .iter()
            .enumerate()
            .any(|(i, c)| placed(i) && c.pane_id == cell.pane_id && c.conn == cell.conn)
    }

    /// The index of the cell shown as a float zoom, if there is one.
    pub fn floated(&self) -> Option<usize> {
        (self.zoom == Some(ZoomMode::Float) && self.focused < self.cells.len())
            .then_some(self.focused)
    }

    /// Build the automatic layout tree over the current cells (keyed by stable
    /// id, with the focused cell as the active pane). Used both to place cells
    /// when there is no `custom_tree` and to seed a `custom_tree` on the first
    /// manual resize/move.
    pub fn auto_tree(&self) -> LayoutNode {
        let ids: Vec<PaneId> = self.cells.iter().map(|c| c.id).collect();
        let focused_id = self.focused_id();
        self.layout.build_tree(&ids, focused_id)
    }

    /// The stable id of the focused cell, or `0` when the view is empty.
    pub fn focused_id(&self) -> u64 {
        self.cells.get(self.focused).map(|c| c.id).unwrap_or(0)
    }

    /// The array index of the cell with stable `id`, if present.
    pub fn index_of_id(&self, id: u64) -> Option<usize> {
        self.cells.iter().position(|c| c.id == id)
    }

    /// The layout name shown in the status bar: `custom` while a `custom_tree`
    /// is active, otherwise the automatic mode's name.
    pub fn layout_name(&self) -> &str {
        if self.custom_tree.is_some() {
            "custom"
        } else {
            self.layout.name()
        }
    }

    /// Prune the cell with stable `id` from `custom_tree` (if one is active),
    /// collapsing the tree via the normal close path. When the tree becomes
    /// empty it is cleared to `None` so the view falls back to automatic layout.
    ///
    /// Phase 2: tree maintenance is owned by the server
    /// ([`ServerState::view_remove_cell`](crate::server::session::ServerState));
    /// the client only mirrors the resulting `custom_tree`. Kept as a test-only
    /// helper for the geometry tests below.
    #[cfg(test)]
    pub fn prune_from_tree(&mut self, id: u64) {
        if let Some(tree) = self.custom_tree.as_mut() {
            if tree.close_pane(id).is_none() {
                self.custom_tree = None;
            }
        }
    }

    /// Clamp `focused` into range after the cell list changed.
    ///
    /// Phase 2: focus is server-owned and clamped in [`ClientView::from_info`];
    /// kept as a test-only helper.
    #[cfg(test)]
    pub fn clamp_focus(&mut self) {
        if self.cells.is_empty() {
            self.focused = 0;
        } else if self.focused >= self.cells.len() {
            self.focused = self.cells.len() - 1;
        }
    }

    /// Move focus in the given direction. Returns `true` if the focused cell
    /// actually changed.
    ///
    /// `cells` is the already-reduced cell area (`cells_area(terminal)`), the
    /// SAME rect the cell rects are laid out in, so the neighbor search runs on
    /// the geometry the user sees.
    ///
    /// Automatic Monocle keeps a paging model: only the focused cell is visible,
    /// so left/up = previous cell, right/down = next cell through the underlying
    /// list. Every other layout, a hand arrangement made from Monocle included,
    /// is geometry-driven via the server's [`focus_in_direction`] over the view's current cell tree
    /// (its `custom_tree` when set, else a fresh automatic tree over the cell
    /// pseudo-ids), so focus stays correct after a move/resize restructures the
    /// tree. The tree is cloned for the query so focus movement never mutates a
    /// persisted arrangement.
    pub fn move_focus(&mut self, dir: FocusDirection, cells: Rect) -> bool {
        let n = self.cells.len();
        if n == 0 {
            return false;
        }
        if self.is_monocle() {
            let new = match dir {
                FocusDirection::Left | FocusDirection::Up => self.focused.saturating_sub(1),
                FocusDirection::Right | FocusDirection::Down => (self.focused + 1).min(n - 1),
            };
            let changed = new != self.focused;
            self.focused = new;
            return changed;
        }
        // Geometry-driven: resolve the spatial neighbor on the real cell tree.
        let mut tree = match &self.custom_tree {
            Some(t) => t.clone(),
            None => self.auto_tree(),
        };
        let focused_id = self.focused_id();
        if let Some(new_id) = focus_in_direction(&mut tree, cells, focused_id, dir, 0) {
            if let Some(idx) = self.index_of_id(new_id) {
                let changed = idx != self.focused;
                self.focused = idx;
                return changed;
            }
        }
        false
    }
}

/// What a request to enter view `id` comes to, given the cache as it is now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewEntry {
    /// No cached view has that id: it was deleted after the requester's list
    /// was built.
    Gone,
    /// The view at this cache index is already on screen.
    OnScreen(usize),
    /// Enter the view at this cache index.
    Enter(usize),
}

/// Resolve a request to enter view `id` BY ID against the cache `ids`, in cache
/// order. A requester's list (the session manager's rows, a sidebar panel's)
/// can be one `ViewList` behind the cache, so an index from it could name a
/// different view.
pub fn resolve_view_entry(
    ids: impl IntoIterator<Item = ViewId>,
    active_view: Option<usize>,
    id: ViewId,
) -> ViewEntry {
    match ids.into_iter().position(|v| v == id) {
        None => ViewEntry::Gone,
        Some(idx) if active_view == Some(idx) => ViewEntry::OnScreen(idx),
        Some(idx) => ViewEntry::Enter(idx),
    }
}

// ---------------------------------------------------------------------------
// Geometry
// ---------------------------------------------------------------------------

/// The sub-rectangle of `area` available to cells: `area` minus the bottom row,
/// which is reserved for the view's status bar. Everything that positions cells
/// ([`cell_rects`], and therefore [`composite`], [`cell_at`],
/// [`focused_cursor`] and the subscription sizing) goes through this, so cells
/// can never overwrite the status row.
pub fn cells_area(area: Rect) -> Rect {
    Rect {
        height: area.height.saturating_sub(1),
        ..area
    }
}

/// The 1-row strip at the TOP of the cell area reserved, in `Monocle` only, for
/// a tab-like list of every cell's title (mirroring a regular Monocle tab's
/// stacked-pane strip). Returns that rect, or `None` for non-Monocle layouts and
/// for a cell area too short to host both the strip and a cell below it
/// (`cells_area().height < 2`). The focused cell renders BELOW this strip; see
/// [`cell_rects`], which subtracts it so the focused cell never overwrites it.
pub fn monocle_strip_rect(view: &ClientView, area: Rect) -> Option<Rect> {
    // No strip under a fullscreen zoom (the focused cell fills everything) or
    // when a manual `custom_tree` is active (cells are tiled, not stacked). A
    // float leaves the arrangement as it is, so the strip stays. Keeping the
    // guard here means `cell_rects`, `composite` and `cell_at` can never disagree
    // about whether the strip row exists.
    if view.zoom == Some(ZoomMode::Fullscreen) {
        return None;
    }
    if !view.is_monocle() {
        return None;
    }
    let inner = cells_area(area);
    if inner.height < 2 {
        return None;
    }
    Some(Rect { height: 1, ..inner })
}

/// Compute the outer rectangle for each of `n` cells within `area` (minus the
/// reserved status row), using the automatic layout engine.
///
/// Each cell index `i` is treated as a pseudo-[`PaneId`] (`i as PaneId`); the
/// layout's `build_tree` places those pseudo-panes and [`compute_layout`] turns
/// the tree into rects. The result is indexed by cell: `out[i]` is `Some(rect)`
/// when cell `i` is visible in the current layout, or `None` when it is hidden
/// (Monocle hides every cell except the focused one).
///
/// Returns a vector of exactly `n` entries (empty when the view has no cells).
///
/// The cells are keyed by their stable [`ViewCell::id`], so an active
/// `custom_tree` (built once and mutated by resize/move) survives cell add/remove
/// without index shifts corrupting it. Under a fullscreen zoom only the focused
/// cell is placed (filling the whole cell area), and under a float it is placed
/// at the box with every other cell where the layout puts it. Otherwise a
/// `custom_tree` drives the rects, or a fresh automatic tree built from the
/// current ids.
pub fn cell_rects(view: &ClientView, area: Rect) -> Vec<Option<Rect>> {
    let n = view.cells.len();
    if n == 0 {
        return Vec::new();
    }
    // Zoom: the focused cell fills the entire cell area, everything else hidden.
    // The strip is suppressed under this zoom (see `monocle_strip_rect`), so the
    // focused cell gets the full `cells_area`.
    if view.zoom == Some(ZoomMode::Fullscreen) {
        let mut out = vec![None; n];
        if view.focused < n {
            out[view.focused] = Some(cells_area(area));
        }
        return out;
    }
    let mut out = layout_rects(view, area);
    if let (Some(floated), Some(rect)) = (view.floated(), float_box(view, area)) {
        out[floated] = Some(rect);
    }
    out
}

/// The box a float zoom is drawn in, frame included, or `None` with no float. A
/// tab's box comes from the same function over the same area, the rows above the
/// status bar of the rect the content is drawn in.
pub fn float_box(view: &ClientView, area: Rect) -> Option<Rect> {
    view.floated()?;
    Some(float_zoom_box(cells_area(area), view.float_pct).0)
}

/// The border style of cell `idx`. A float is always framed, as a tab's is,
/// because its box and the size of its pane do not depend on the session's style.
pub fn cell_style<'a>(view: &ClientView, idx: usize, style: &'a BorderStyle) -> &'a BorderStyle {
    if view.floated() == Some(idx) {
        &BorderStyle::ZellijStyle
    } else {
        style
    }
}

/// Whether a press ends the float: there is one, and the press is outside its
/// box. `at` is the press in the view's coordinates, and `None` is a press
/// outside the view, on a sidebar, which is outside the box too.
pub fn press_ends_float(view: &ClientView, area: Rect, at: Option<(u16, u16)>) -> bool {
    float_box(view, area).is_some_and(|rect| !at.is_some_and(|(x, y)| rect_holds(rect, x, y)))
}

fn rect_holds(rect: Rect, x: u16, y: u16) -> bool {
    x >= rect.x && x < rect.x + rect.width && y >= rect.y && y < rect.y + rect.height
}

/// The index of the cell on top at `(x, y)`, given [`cell_rects`]. A float's box
/// overlaps the tiles of other cells, so it is tested first.
fn cell_on_top(view: &ClientView, rects: &[Option<Rect>], x: u16, y: u16) -> Option<usize> {
    let holds = |r: &Option<Rect>| r.is_some_and(|rect| rect_holds(rect, x, y));
    view.floated()
        .filter(|&i| rects.get(i).is_some_and(holds))
        .or_else(|| rects.iter().position(holds))
}

/// Cells sit edge to edge: a zellij frame or a tmux divider is drawn inside a
/// cell's rect.
const VIEW_GAP: u16 = 0;

/// The tree the cells are laid out from and the area it is laid out over,
/// ignoring any zoom. [`layout_rects`] and [`view_splits`] both start here, so
/// a divider is always found where the cells were put.
fn layout_frame(view: &ClientView, area: Rect) -> (std::borrow::Cow<'_, LayoutNode>, Rect) {
    let mut inner = cells_area(area);
    // Monocle reserves the top row of the cell area for the title strip, so the
    // focused cell tiles the region BELOW it (never overwriting the strip).
    if let Some(strip) = monocle_strip_rect(view, area) {
        inner.y = inner.y.saturating_add(strip.height);
        inner.height = inner.height.saturating_sub(strip.height);
    }
    (view_tree(view), inner)
}

/// The persistent manual arrangement if there is one, else the automatic tree.
fn view_tree(view: &ClientView) -> std::borrow::Cow<'_, LayoutNode> {
    match &view.custom_tree {
        Some(t) => std::borrow::Cow::Borrowed(t),
        None => std::borrow::Cow::Owned(view.auto_tree()),
    }
}

/// Every split a border drag can move: none under a zoom, in an automatic
/// Monocle, or with fewer than two cells.
fn view_splits(view: &ClientView, area: Rect) -> Vec<SplitGeom> {
    if view.zoom.is_some() || view.is_monocle() || view.cells.len() < 2 {
        return Vec::new();
    }
    let (tree, inner) = layout_frame(view, area);
    layout::compute_splits(&tree, inner, VIEW_GAP)
}

/// The split whose divider band holds `(x, y)`, by the band a tab's divider
/// uses ([`crate::server::compositor::divider_at`]).
pub fn view_split_at(
    view: &ClientView,
    area: Rect,
    style: &BorderStyle,
    x: u16,
    y: u16,
) -> Option<SplitGeom> {
    let splits = view_splits(view, area);
    if splits.is_empty() {
        return None;
    }
    let content: Vec<(PaneId, Rect)> = layout_rects(view, area)
        .into_iter()
        .enumerate()
        .filter_map(|(i, rect)| Some((view.cells[i].id, cell_content_rect(view, i, rect?, style))))
        .collect();
    crate::server::compositor::divider_at(&splits, style, &content, x, y).cloned()
}

/// The split at `path`, if the view on screen still has one of `direction`
/// there. A drag re-reads it on every motion, because a `ViewList` may have
/// re-laid the view since the press.
pub fn view_split_by_path(
    view: &ClientView,
    area: Rect,
    path: &[bool],
    direction: &Direction,
) -> Option<SplitGeom> {
    view_splits(view, area)
        .into_iter()
        .find(|s| s.path == path && s.direction == *direction)
}

/// The cells on each side of the split at `path`. A drag keeps them from its
/// press: a tree re-laid by another terminal can put a different split at the
/// same path with the same direction, and only its cells tell the two apart.
pub fn view_split_sides(view: &ClientView, path: &[bool]) -> Option<(Vec<u64>, Vec<u64>)> {
    let side = |node: &LayoutNode| {
        let mut ids = layout::all_pane_ids(node);
        ids.sort_unstable();
        ids
    };
    match layout::node_at(&view_tree(view), path)? {
        LayoutNode::Split { first, second, .. } => Some((side(first), side(second))),
        LayoutNode::Stack { .. } => None,
    }
}

/// The ratio a border drag at `(x, y)` asks for, `grab` cells off the boundary
/// as it was pressed.
pub fn view_split_ratio(split: &SplitGeom, grab: i32, x: u16, y: u16) -> f32 {
    layout::ratio_for(split, VIEW_GAP, grab, x, y)
}

/// Where the layout puts each cell, ignoring any zoom. See [`cell_rects`].
fn layout_rects(view: &ClientView, area: Rect) -> Vec<Option<Rect>> {
    let n = view.cells.len();
    let (tree, inner) = layout_frame(view, area);
    let placed = compute_layout(&tree, inner, VIEW_GAP);
    let mut out = vec![None; n];
    for (id, rect) in placed {
        if let Some(idx) = view.index_of_id(id) {
            out[idx] = Some(rect);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Compositing
// ---------------------------------------------------------------------------

/// The border color for a view cell, resolved from the SAME theme roles a
/// normal tab's panes use: `frame_active_fg` for the focused cell,
/// `frame_fg` for every other one. Threading the theme through is what makes a
/// view's borders indistinguishable from a normal tab's (the previous hardcoded
/// `Indexed(10)`/`Indexed(8)` pair did not match any theme).
fn cell_border_fg(theme: &CompositorTheme, focused: bool) -> CellColor {
    // Delegates rather than restates: the active/inactive choice is one rule,
    // shared with the panes and the sidebar frame. Kept as a named wrapper
    // because "focused" reads better than "active" at the call site here.
    crate::server::compositor::border_fg(theme, focused)
}

/// The content region of cell `idx` in the outer rect `rect`: what is left once
/// the border style has taken its share, a tmux stack's bar included. By
/// [`pane_content_rect`], the one rule a tab's panes are sized and drawn by, so
/// that painting, cursor placement, mouse mapping and the size a cell demands
/// can never disagree. A float's box has a frame whatever the style, and a
/// fullscreen zoom covers the bar.
pub(crate) fn cell_content_rect(
    view: &ClientView,
    idx: usize,
    rect: Rect,
    style: &BorderStyle,
) -> Rect {
    let under_bar = view.zoom != Some(ZoomMode::Fullscreen) && view.slot_mates(idx).is_some();
    pane_content_rect(cell_style(view, idx, style), rect, under_bar)
}

/// The title bar of a slot that holds several cells.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StackBar {
    /// The columns the titles are laid out over, one row high: between the
    /// corners of a zellij frame, or the whole top row of a tmux slot.
    pub strip: Rect,
    /// The slot's cells as indices into [`ClientView::cells`], in title order.
    pub members: Vec<usize>,
    /// The position in `members` of the cell that is shown.
    pub active: usize,
}

/// The bar of every slot that holds several cells in a hand arrangement.
/// Drawing and hit-testing both start here. Automatic Monocle has its own strip
/// ([`monocle_strip_rect`]), a fullscreen zoom covers the bars, and a slot too
/// small for a bar by the tab's rules has none.
pub fn stack_bars(view: &ClientView, area: Rect, style: &BorderStyle) -> Vec<StackBar> {
    if view.zoom == Some(ZoomMode::Fullscreen) {
        return Vec::new();
    }
    layout_rects(view, area)
        .into_iter()
        .enumerate()
        .filter_map(|(idx, rect)| {
            let rect = rect?;
            let (members, active) = view.slot_mates(idx)?;
            let strip = match style {
                BorderStyle::ZellijStyle if fits_zellij_border(rect.width, rect.height) => Rect {
                    x: rect.x + 1,
                    width: rect.width - 2,
                    height: 1,
                    ..rect
                },
                BorderStyle::TmuxStyle if rect.height >= 2 => Rect { height: 1, ..rect },
                _ => return None,
            };
            Some(StackBar {
                strip,
                members,
                active,
            })
        })
        .collect()
}

/// The cell whose title is drawn at `(x, y)` of `strip`, which lists `members`.
fn title_at(
    view: &ClientView,
    strip: Rect,
    members: &[usize],
    (x, y): (u16, u16),
    style: &BorderStyle,
    theme: &CompositorTheme,
) -> Option<usize> {
    if !rect_holds(strip, x, y) {
        return None;
    }
    let titles: Vec<String> = members
        .iter()
        .map(|&i| cell_title(&view.cells[i]))
        .collect();
    let rel = (x - strip.x) as usize;
    tab_strip_layout(&titles, strip.width as usize, style, theme)
        .into_iter()
        .find(|e| rel >= e.start && rel < e.end)
        .map(|e| members[e.index])
}

/// The cell whose title in a [`StackBar`] is at `(x, y)`. A float's box covers
/// the bars.
pub fn stack_label_at(
    view: &ClientView,
    area: Rect,
    x: u16,
    y: u16,
    style: &BorderStyle,
    theme: &CompositorTheme,
) -> Option<usize> {
    if float_box(view, area).is_some_and(|r| rect_holds(r, x, y)) {
        return None;
    }
    stack_bars(view, area, style)
        .iter()
        .find_map(|bar| title_at(view, bar.strip, &bar.members, (x, y), style, theme))
}

/// What a stack command does in `view`: the message for the local server, or
/// the words that say why there is nothing to do. `None` for any other command.
/// The neighbour is picked here, on this terminal's geometry, and sent by id.
/// `add_key` is the binding that adds an existing pane to a view.
pub fn stack_command(
    view: &ClientView,
    area: Rect,
    cmd: &RemuxCommand,
    add_key: Option<&str>,
) -> Option<Result<ClientMessage, String>> {
    enum Ask {
        Into(FocusDirection),
        Out(FocusDirection),
        Step(bool),
        Add,
    }
    let ask = match cmd {
        RemuxCommand::PaneStackIntoLeft => Ask::Into(FocusDirection::Left),
        RemuxCommand::PaneStackIntoRight => Ask::Into(FocusDirection::Right),
        RemuxCommand::PaneStackIntoUp => Ask::Into(FocusDirection::Up),
        RemuxCommand::PaneStackIntoDown => Ask::Into(FocusDirection::Down),
        RemuxCommand::PaneUnstackLeft => Ask::Out(FocusDirection::Left),
        RemuxCommand::PaneUnstackRight => Ask::Out(FocusDirection::Right),
        RemuxCommand::PaneUnstackUp => Ask::Out(FocusDirection::Up),
        RemuxCommand::PaneUnstackDown => Ask::Out(FocusDirection::Down),
        RemuxCommand::PaneStackNext => Ask::Step(true),
        RemuxCommand::PaneStackPrev => Ask::Step(false),
        RemuxCommand::PaneStackAdd => Ask::Add,
        _ => return None,
    };
    if view.cells.is_empty() {
        return Some(Err("stack: this view has no cells".into()));
    }
    let (id, cell_id) = (view.id, view.focused_id());
    Some(match ask {
        Ask::Into(dir) => match view.stack_neighbor(dir.clone(), area) {
            Some(target) => Ok(ClientMessage::ViewStackCell {
                id,
                cell_id,
                target,
            }),
            None => {
                let side = match dir {
                    FocusDirection::Left => "to the left",
                    FocusDirection::Right => "to the right",
                    FocusDirection::Up => "above",
                    FocusDirection::Down => "below",
                };
                Err(format!("stack: no cell {side}"))
            }
        },
        Ask::Out(dir) if view.in_stack() => Ok(ClientMessage::ViewUnstackCell { id, cell_id, dir }),
        Ask::Out(_) => Err("unstack: this cell is not in a stack".into()),
        Ask::Step(next) => view
            .stack_step(next)
            .map(|cell_id| ClientMessage::ViewSetFocus { id, cell_id })
            .ok_or_else(|| "stack: this cell is not in a stack".into()),
        Ask::Add => {
            let how = add_key.map_or(String::new(), |key| format!(", add one with {key}"));
            Err(format!("stack add: a view shows existing panes{how}"))
        }
    })
}

/// Composite a view into an `area.height` x `area.width` buffer of
/// [`RenderCell`]s, ready to hand to
/// [`Renderer::render_full`](crate::client::renderer::Renderer::render_full).
///
/// Cells are placed within [`cells_area`] (the terminal minus the reserved
/// status row); the status row itself is drawn separately by
/// [`draw_status_bar`]. Each cell is framed exactly as a normal tab's pane is in
/// `style` — a rounded, theme-colored box border in `ZellijStyle` (drawn by the
/// server's own [`draw_zellij_border`]), or edge-to-edge content with
/// [`draw_tmux_dividers`] between adjacent cells in `TmuxStyle` — and its
/// snapshot is blitted bottom-anchored into the interior, clipped to the
/// interior's width/height. Cells with no snapshot yet show a centered
/// placeholder label. In `Monocle` only the focused cell is drawn.
///
/// `area` is expected to have its origin at the buffer origin in normal use
/// (the full terminal, `x = y = 0`); rect coordinates are translated back to
/// buffer-local space so a non-zero origin still composites correctly.
pub fn composite(
    view: &ClientView,
    area: Rect,
    theme: &CompositorTheme,
    mode: &str,
    style: &BorderStyle,
) -> Vec<Vec<RenderCell>> {
    let w = area.width as usize;
    let h = area.height as usize;
    let mut buf = vec![vec![RenderCell::default(); w]; h];
    if w == 0 || h == 0 {
        return buf;
    }
    let inner = cells_area(area);
    // A view with no cells (freshly created, or all removed) shows a centered
    // hint rather than a blank screen. `draw_centered` clamps the label to the
    // available width, so it degrades gracefully on a tiny terminal. Keep it
    // within the cell region so it never lands on the status row.
    if view.cells.is_empty() {
        let ih = (inner.height as usize).max(1);
        draw_centered(
            &mut buf,
            0,
            0,
            inner.width as usize,
            ih,
            "Add panes to this view",
        );
        return buf;
    }

    // The floated cell's tile keeps its place as an empty, unfocused frame, as a
    // tab's slot does: its pane has the size of the box, so it cannot fill the
    // tile.
    let floated = view.floated();
    let rects = match floated {
        Some(_) => layout_rects(view, area),
        None => cell_rects(view, area),
    };
    let bars = stack_bars(view, area, style);
    for (i, cell) in view.cells.iter().enumerate() {
        let Some(Some(rect)) = rects.get(i) else {
            continue;
        };
        let bar = bars.iter().find(|b| b.members[b.active] == i);
        let local = buffer_local(*rect, area);
        let focused = i == view.focused && floated != Some(i);
        draw_cell_frame(&mut buf, local, view, i, bar, focused, theme, mode, style);
        if floated != Some(i) {
            draw_cell_content(&mut buf, cell, cell_content_rect(view, i, local, style));
        }
    }
    // Tmux style draws no per-cell border, so adjacent cells are separated by the
    // same 1-column/1-row dividers the server puts between tmux panes. Fed the
    // buffer-local rects (the shared helper writes in buffer coordinates).
    if matches!(style, BorderStyle::TmuxStyle) {
        let local: Vec<(PaneId, Rect)> = view
            .cells
            .iter()
            .enumerate()
            .filter_map(|(i, c)| {
                let rect = rects.get(i).copied().flatten()?;
                Some((c.id, buffer_local(rect, area)))
            })
            .collect();
        if local.len() > 1 {
            draw_tmux_dividers(&mut buf, &local, theme);
        }
    }
    // Monocle shows only the focused cell, so draw a top strip listing EVERY
    // cell's title (like a regular Monocle tab's stacked-pane strip) to reveal
    // the panes the user can page to. Drawn LAST so it always wins the reserved
    // row even if the cell geometry above ever regressed.
    if let Some(strip) = monocle_strip_rect(view, area) {
        draw_monocle_strip(&mut buf, area, strip, view, theme, mode, style);
    }
    if let (Some(i), Some(rect)) = (floated, float_box(view, area)) {
        // Cleared first, so a snapshot smaller than the box shows nothing of what
        // is under it.
        for row in rect.y..rect.y.saturating_add(rect.height) {
            for col in rect.x..rect.x.saturating_add(rect.width) {
                put(
                    &mut buf,
                    row.saturating_sub(area.y) as usize,
                    col.saturating_sub(area.x) as usize,
                    RenderCell::default(),
                );
            }
        }
        let local = buffer_local(rect, area);
        let framed = &BorderStyle::ZellijStyle;
        draw_cell_frame(&mut buf, local, view, i, None, true, theme, mode, framed);
        let content = cell_content_rect(view, i, local, framed);
        draw_cell_content(&mut buf, &view.cells[i], content);
    }
    buf
}

/// `rect` in the coordinates of a buffer whose origin is `area`'s.
fn buffer_local(rect: Rect, area: Rect) -> Rect {
    Rect {
        x: rect.x.saturating_sub(area.x),
        y: rect.y.saturating_sub(area.y),
        ..rect
    }
}

/// Index of the cell whose rect contains the point `(x, y)`, for mouse-click
/// focus. `None` when the view is empty or the click lands outside every cell
/// (including a click on the reserved status row). In `Monocle` only the
/// focused cell has a rect below the strip, but a click landing on a title in
/// the top strip resolves to THAT cell, so clicking a strip entry pages to it;
/// any other in-bounds click resolves to the focused cell. A title in a
/// [`StackBar`] likewise resolves to the cell it names, shown or not.
pub fn cell_at(
    view: &ClientView,
    area: Rect,
    x: u16,
    y: u16,
    style: &BorderStyle,
    theme: &CompositorTheme,
) -> Option<usize> {
    if view.cells.is_empty() {
        return None;
    }
    let rects = cell_rects(view, area);
    // A float is on top of everything, the strip included.
    if let Some(floated) = view.floated() {
        if rects[floated].is_some_and(|rect| rect_holds(rect, x, y)) {
            return Some(floated);
        }
    }
    // Monocle title strip: a click on a strip entry focuses that cell. The strip
    // (row `strip.y`) and the focused cell rect (below it) never overlap, so
    // checking it first is unambiguous.
    if let Some(strip) = monocle_strip_rect(view, area) {
        let all: Vec<usize> = (0..view.cells.len()).collect();
        if let Some(idx) = title_at(view, strip, &all, (x, y), style, theme) {
            return Some(idx);
        }
    }
    stack_label_at(view, area, x, y, style, theme).or_else(|| cell_on_top(view, &rects, x, y))
}

/// The region of the screen a cell's content actually occupies, and where the
/// source pane's grid starts within it.
///
/// Every mouse/visual mapping into a cell goes through this so it can never
/// disagree with what [`draw_cell_content`] painted. `origin` is the top-left of the
/// painted content; `cols`/`rows` is its extent; `src_row0` is the source
/// pane grid row shown on the first painted row.
///
/// `src_row0` is where the two anchoring regimes differ, and getting it
/// backwards shifts every selection by the difference: `draw_cell_content` shows
/// snapshot rows `start..` with `start = sr.saturating_sub(ih)`, so a snapshot
/// TALLER than the interior is bottom-anchored (`src_row0 = sr - ih`, the top of
/// the pane is cut off) while a SHORTER one is top-aligned at row 0 with blank
/// rows below (`src_row0 = 0`), not floated to the bottom.
pub struct CellContentGeometry {
    /// Screen `(x, y)` of the first painted content cell.
    pub origin: (u16, u16),
    /// Painted content width in columns.
    pub cols: u16,
    /// Painted content height in rows.
    pub rows: u16,
    /// Source-pane grid row displayed on the first painted row.
    pub src_row0: u16,
}

/// Content geometry of cell `idx`, or `None` when it paints no content (no
/// rect, a degenerate interior, or an empty snapshot).
///
/// Coordinates are in `area`'s own space, matching [`cell_at`] — in normal use
/// `area` is the full terminal at the origin, so they are screen coordinates.
/// A cell with no snapshot yet, a disconnected one, or one showing the "Active
/// in session" placeholder has no source grid to map into and yields `None`.
pub fn cell_content_geometry(
    view: &ClientView,
    area: Rect,
    idx: usize,
    style: &BorderStyle,
) -> Option<CellContentGeometry> {
    let cell = view.cells.get(idx)?;
    if cell.exited || cell.disconnected || cell.unavailable.is_some() || cell.pending.is_some() {
        return None;
    }
    let snap = cell.snapshot.as_ref()?;
    if snap.session_visible {
        return None;
    }
    let rect = cell_rects(view, area).get(idx).copied().flatten()?;
    if rect.width == 0 || rect.height == 0 {
        return None;
    }
    let inner = cell_content_rect(view, idx, rect, style);
    if inner.width == 0 || inner.height == 0 {
        return None;
    }
    let sr = snap.cells.len();
    if sr == 0 {
        return None;
    }
    // Exactly `blit_snapshot`'s `start`: bottom-anchored when the snapshot overflows
    // the interior, top-aligned (with blank rows below) when it underfills it.
    let src_row0 = sr.saturating_sub(inner.height as usize);
    Some(CellContentGeometry {
        origin: (inner.x, inner.y),
        cols: inner.width.min(snap.cols),
        rows: (inner.height as usize).min(sr) as u16,
        src_row0: src_row0 as u16,
    })
}

/// Map a screen point into cell `idx`'s source-pane content coordinates,
/// clamping to the painted content.
///
/// Clamping (rather than returning `None` off-cell) is what makes drag-select
/// work: the pointer routinely leaves the cell mid-drag, and a drag that runs
/// past the top/bottom content row is exactly the edge the server turns into an
/// auto-scroll step. The gesture stays bound to the cell it started in.
pub fn cell_content_pos(
    view: &ClientView,
    area: Rect,
    idx: usize,
    x: u16,
    y: u16,
    style: &BorderStyle,
) -> Option<(u16, u16)> {
    let g = cell_content_geometry(view, area, idx, style)?;
    let col = x.saturating_sub(g.origin.0).min(g.cols.saturating_sub(1));
    let row_in_view = y.saturating_sub(g.origin.1).min(g.rows.saturating_sub(1));
    Some((col, g.src_row0 + row_in_view))
}

/// Hit-test a screen point to the cell whose *content* contains it, returning
/// `(cell index, content col, content row)`.
///
/// Unlike [`cell_at`] this rejects a point on a cell's border or on the Monocle
/// title strip: those are chrome, not text, so a press there must not start a
/// selection.
pub fn cell_content_at(
    view: &ClientView,
    area: Rect,
    x: u16,
    y: u16,
    style: &BorderStyle,
) -> Option<(usize, u16, u16)> {
    let idx = cell_on_top(view, &cell_rects(view, area), x, y)?;
    let g = cell_content_geometry(view, area, idx, style)?;
    if x < g.origin.0 || x >= g.origin.0 + g.cols || y < g.origin.1 || y >= g.origin.1 + g.rows {
        return None;
    }
    let (col, row) = cell_content_pos(view, area, idx, x, y, style)?;
    Some((idx, col, row))
}

/// Buffer position `(x, y)` of the FOCUSED cell's terminal cursor, if it
/// should be shown. Only the focused cell shows a cursor, and only when its
/// snapshot's cursor is visible and falls within the (clipped, bottom-anchored)
/// interior. Returns `None` (cursor hidden) otherwise -- unfocused cells,
/// disconnected cells, no snapshot, a hidden source cursor, or a cursor
/// scrolled/clipped out of view. Mirrors [`draw_cell_content`]'s geometry exactly so
/// the cursor lands on the character it addresses.
pub fn focused_cursor(view: &ClientView, area: Rect, style: &BorderStyle) -> Option<(u16, u16)> {
    let n = view.cells.len();
    if n == 0 {
        return None;
    }
    let cell = view.cells.get(view.focused)?;
    if cell.exited || cell.disconnected {
        return None;
    }
    let snap = cell.snapshot.as_ref()?;
    // A session-visible cell renders a placeholder, not the pane's content, so it
    // shows no terminal cursor.
    if snap.session_visible {
        return None;
    }
    if !snap.cursor_visible {
        return None;
    }
    let rects = cell_rects(view, area);
    let rect = rects.get(view.focused).copied().flatten()?;
    let inner = cell_content_rect(view, view.focused, buffer_local(rect, area), style);
    if inner.width == 0 || inner.height == 0 {
        return None;
    }
    let (ix, iy) = (inner.x as usize, inner.y as usize);
    let (iw, ih) = (inner.width as usize, inner.height as usize);
    // Bottom-anchoring: the shown window is rows `start..sr` of the snapshot.
    let sr = snap.cells.len();
    let start = sr.saturating_sub(ih);
    let cy = snap.cursor_y as usize;
    let cx = snap.cursor_x as usize;
    if cy < start || cy >= sr || cx >= iw {
        return None; // scrolled above, off the bottom, or clipped right
    }
    let buf_x = ix + cx;
    let buf_y = iy + (cy - start);
    Some((buf_x as u16, buf_y as u16))
}

/// The screen region Visual mode must be scoped to while a view is displayed,
/// as `(origin_x, origin_y, cols, rows, cursor_col, cursor_row)` with the cursor
/// relative to the origin.
///
/// Visual mode is a *copy mode over what is painted*: the client extracts the
/// yank from its own front buffer within `pane_offset`/`visible_*`. In a normal
/// tab those come from the server's `focused_pane_rect`, but a client showing a
/// view is detached, so that rect is a stale leftover describing a pane of some
/// other session's layout -- scoping to it put the cursor in the wrong cell at a
/// meaningless offset. This is the view's own answer, derived from the same
/// [`cell_rects`]/[`cell_content_rect`] geometry that painted the cells.
///
/// The rect is the FOCUSED cell's painted content. When that cell has nothing to
/// select (no snapshot yet, disconnected, or showing the "Active in session"
/// placeholder) the whole interior is used with the cursor at its top-left: the
/// selection is empty, but the cursor is still in the cell the user is looking
/// at, which is the property that was broken. `None` only when the view has no
/// focused cell rect at all (empty view, degenerate geometry) -- the caller then
/// leaves Visual mode scoped as before.
pub fn focused_cell_visual_scope(
    view: &ClientView,
    area: Rect,
    style: &BorderStyle,
) -> Option<(u16, u16, u16, u16, u16, u16)> {
    let idx = view.focused;
    let rect = cell_rects(view, area).get(idx).copied().flatten()?;
    if rect.width == 0 || rect.height == 0 {
        return None;
    }
    let inner = cell_content_rect(view, idx, rect, style);
    if inner.width == 0 || inner.height == 0 {
        return None;
    }
    match cell_content_geometry(view, area, idx, style) {
        Some(g) => {
            // Place the cursor where the cell's own cursor is drawn when it is
            // visible; otherwise the last content row, mirroring how Visual mode
            // opens at the bottom of a normal pane.
            let (cc, cr) = match focused_cursor(view, area, style) {
                Some((cx, cy)) => (
                    cx.saturating_sub(g.origin.0).min(g.cols.saturating_sub(1)),
                    cy.saturating_sub(g.origin.1).min(g.rows.saturating_sub(1)),
                ),
                None => (0, g.rows.saturating_sub(1)),
            };
            Some((g.origin.0, g.origin.1, g.cols, g.rows, cc, cr))
        }
        None => Some((inner.x, inner.y, inner.width, inner.height, 0, 0)),
    }
}

/// Paint a pane snapshot into the `iw` x `ih` rectangle at `(ix, iy)` of `buf`.
///
/// This is THE way a streamed [`PaneSnapshot`] becomes cells. A View cell is one
/// caller ([`draw_cell_content`]); the `files` sidebar panel is the other, because a
/// file-manager panel is a pane snapshot painted into a rect and nothing else --
/// the same problem, and so deliberately not a second blitter.
///
/// Bottom-anchored: when the snapshot is taller than the rectangle its LAST `ih`
/// rows are shown, so a shell's newest output is what stays visible; when it is
/// shorter, it is top-aligned and the rows below are left as they were.
pub(crate) fn blit_snapshot(
    buf: &mut [Vec<RenderCell>],
    ix: usize,
    iy: usize,
    iw: usize,
    ih: usize,
    snap: &PaneSnapshot,
) {
    let sr = snap.cells.len();
    let start = sr.saturating_sub(ih);
    for r in 0..ih {
        let src = start + r;
        if src >= sr {
            break;
        }
        let row = &snap.cells[src];
        for c in 0..iw {
            match row.get(c) {
                Some(rc) => put(buf, iy + r, ix + c, rc.clone()),
                None => break,
            }
        }
    }
}

/// Write a single cell into the buffer if the coordinates are in range.
fn put(buf: &mut [Vec<RenderCell>], y: usize, x: usize, cell: RenderCell) {
    if let Some(row) = buf.get_mut(y) {
        if let Some(slot) = row.get_mut(x) {
            *slot = cell;
        }
    }
}

/// Draw the frame of cell `idx` into `buf`, if `style` gives it one, and the
/// `bar` of the slot it is shown in. `rect` is in buffer coordinates.
///
/// Everything here is the SERVER's own border code, so a view cell is
/// indistinguishable from a normal tab's pane:
/// - `ZellijStyle`: [`draw_zellij_border`] paints the rounded corners, the
///   `frame_active_fg`/`frame_fg` edges and the titles in the top border. A cell
///   with a slot of its own is handed over as a single-entry "stack", which is
///   exactly the shape a named single pane presents.
/// - `TmuxStyle`: no border at all (as the server gives tmux panes none), only
///   the stack's tab bar; [`composite`] draws the dividers between adjacent
///   cells afterwards. The focus cue is the cursor, exactly as in a normal
///   tmux-style tab.
#[allow(clippy::too_many_arguments)]
fn draw_cell_frame(
    buf: &mut [Vec<RenderCell>],
    rect: Rect,
    view: &ClientView,
    idx: usize,
    bar: Option<&StackBar>,
    focused: bool,
    theme: &CompositorTheme,
    mode: &str,
    style: &BorderStyle,
) {
    let (members, active) = match bar {
        Some(bar) => (bar.members.clone(), bar.active),
        None => (vec![idx], 0),
    };
    let titles = members
        .iter()
        .map(|&i| cell_title(&view.cells[i]))
        .collect();
    let ids = members.iter().map(|&i| view.cells[i].id).collect();
    let stack_info = Some((titles, ids, active));
    match style {
        BorderStyle::ZellijStyle if fits_zellij_border(rect.width, rect.height) => {
            draw_zellij_border(
                buf,
                rect,
                &cell_border_fg(theme, focused),
                &stack_info,
                view.cells[idx].id,
                mode,
                theme,
            );
        }
        BorderStyle::TmuxStyle if bar.is_some() => {
            let mut regions = HitRegions::default();
            draw_tmux_tab_bar(buf, rect, &stack_info, mode, &mut regions, theme);
        }
        _ => {}
    }
}

/// Paint what a cell holds into its interior: the snapshot, or the label that
/// says why there is none.
fn draw_cell_content(buf: &mut [Vec<RenderCell>], cell: &ViewCell, content: Rect) {
    let (ix, iy) = (content.x as usize, content.y as usize);
    let (iw, ih) = (content.width as usize, content.height as usize);
    // The source PANE is gone: the server said so, which outranks every other
    // state -- `disconnected`/`unavailable` are guesses about reachability, this
    // is a reported fact. Any snapshot still held is stale by definition, so it
    // is never painted (the client also drops it on the event).
    if cell.exited {
        draw_centered(buf, ix, iy, iw, ih, "pane closed");
        return;
    }

    if let Some(label) = pending_label(cell) {
        draw_centered(buf, ix, iy, iw, ih, &label);
        return;
    }

    // A disconnected cell shows a centered `disconnected` label instead of a
    // (now stale) snapshot -- its source is gone.
    if cell.disconnected {
        draw_centered(buf, ix, iy, iw, ih, "disconnected");
        return;
    }

    // A cell this terminal cannot reach names the reason (`connecting to x…`,
    // `not connected: x`). No snapshot can arrive while that holds, so saying so
    // is strictly better than an eternal `waiting…`; any content still shown
    // would be stale, since even the subscription never went out.
    if let Some(reason) = &cell.unavailable {
        draw_centered(buf, ix, iy, iw, ih, reason);
        return;
    }

    match &cell.snapshot {
        // The source pane is shown full-size in its real session: don't render
        // the (full-size, un-reflowed) streamed content into this smaller cell.
        // Show a centered placeholder naming where it's active instead.
        Some(snap) if snap.session_visible => {
            let label = format!("● Active in {}", cell_title(cell));
            draw_centered(buf, ix, iy, iw, ih, &label);
        }
        Some(snap) => blit_snapshot(buf, ix, iy, iw, ih, snap),
        None => {
            // No snapshot yet: centered `waiting for <title>…` placeholder.
            let label = format!("waiting for {}…", cell_title(cell));
            draw_centered(buf, ix, iy, iw, ih, &label);
        }
    }
}

/// The label a pending cell shows in place of content. An unverified cell
/// shows the reason the subscribe pass found for it (`unavailable`, set by
/// `pending_reason` in main.rs, such as a build mismatch), and otherwise names
/// the cell it is checking.
fn pending_label(cell: &ViewCell) -> Option<String> {
    Some(match cell.pending? {
        CellPending::Dormant => "session not restored".to_string(),
        CellPending::Unverified => cell
            .unavailable
            .clone()
            .unwrap_or_else(|| format!("checking {}…", cell_title(cell))),
    })
}

/// The cell's border/label title: its `session / tab` (host-prefixed for
/// remotes) once known, else the cell's identity — `<host>: pane <id>` for a
/// remote source, `pane <id>` for a local one.
///
/// The fallback must read sensibly BOTH standalone (the top-border label) and
/// nested inside a sentence (`waiting for {}…`, `● Active in {}`), which is why
/// it is not itself a status word: a "waiting…" fallback composed into the
/// no-snapshot placeholder produced the nonsense `waiting for waiting……`.
/// Never empty — the Monocle strip's tab widths derive from these titles.
fn cell_title(cell: &ViewCell) -> String {
    cell.title.clone().unwrap_or_else(|| match &cell.conn {
        ConnId::Remote(host) => format!("{host}: pane {}", cell.pane_id),
        ConnId::Local => format!("pane {}", cell.pane_id),
    })
}

/// The label a View cell is given from its source pane's `PaneContent`.
///
/// `None` when the server could not place the pane (an empty `session`), so the
/// cell keeps its `waiting…` fallback. With a `pane_title` template the label
/// is the pane's name alone, since the template can include `{session}` and
/// `{tab}` itself. Without one, the name leads and the `session / tab`
/// location follows, host-prefixed for a remote source. A server that sends no
/// name gets the location alone.
pub fn cell_label(
    conn: &ConnId,
    session: &str,
    tab: &str,
    name: Option<&crate::protocol::PaneNameInfo>,
    template: Option<&str>,
) -> Option<String> {
    if session.is_empty() {
        return None;
    }
    let host = match conn {
        ConnId::Remote(host) => host.as_str(),
        ConnId::Local => "",
    };
    let location = match conn {
        ConnId::Remote(host) => format!("{host}: {session} / {tab}"),
        ConnId::Local => format!("{session} / {tab}"),
    };
    let Some(info) = name else {
        return Some(location);
    };
    let name = match &info.custom {
        Some(custom) => custom.clone(),
        None => crate::config::pane_title::display_name(
            template,
            &crate::config::pane_title::NameParts {
                title: info.title.as_deref(),
                command: &info.command,
                session,
                tab: info.tab_index,
                cwd: info.cwd.as_deref(),
                host,
            },
        ),
    };
    Some(match template {
        Some(_) => name,
        None => format!("{name} \u{b7} {location}"),
    })
}

// (The Monocle strip's tab geometry lives in
// `compositor::tab_strip_layout` — the SAME function that places the tabs
// `draw_monocle_strip` paints, so a click can never land off the tab drawn
// there. This module used to carry its own copy of the formula, which did not
// model the single-title case and so was off by one for a 1-cell view.)

/// Draw the Monocle title strip on `strip` (the reserved top row of the cell
/// area): a tab-like list of EVERY cell's title, rendered by the SAME server
/// function a normal stacked pane uses in the current `style`, so the strip is
/// pixel-identical to a normal Monocle tab's —
/// [`build_top_border_content`](crate::server::compositor::build_top_border_content)
/// for `ZellijStyle` (top-border tabs: fixed tab width, the active tab filled
/// with `theme.mode_colors(mode)`, inactive tabs on `tab_inactive_bg`) and
/// [`draw_tmux_tab_bar`](crate::server::compositor::draw_tmux_tab_bar) for
/// `TmuxStyle` (status-bar-colored bar). Tabs are separated by `" | "`, or by a
/// one-space gap when `tab_style` caps the strip.
///
/// The cells' [`ViewCell::id`]s serve as the pseudo-pane ids and the focused
/// cell index as the active index. In zellij style the strip is drawn in the
/// focused-frame color (`frame_active_fg`): the whole strip belongs to the
/// focused view, exactly as a focused pane's border does.
fn draw_monocle_strip(
    buf: &mut [Vec<RenderCell>],
    area: Rect,
    strip: Rect,
    view: &ClientView,
    theme: &CompositorTheme,
    mode: &str,
    style: &BorderStyle,
) {
    let by = (strip.y as usize).saturating_sub(area.y as usize);
    let bx = (strip.x as usize).saturating_sub(area.x as usize);
    let width = strip.width as usize;
    if width == 0 {
        return;
    }
    // Same titles vector `cell_at`/`tab_strip_layout` hit-test against, so the
    // rendered tab boundaries and the click boundaries derive from identical
    // inputs. `cell_title` is never empty, so the pseudo-id fallback inside
    // `build_top_border_content` never fires and both `max_name_len`
    // computations provably agree.
    let titles: Vec<String> = view.cells.iter().map(cell_title).collect();
    let pseudo_ids: Vec<PaneId> = view.cells.iter().map(|c| c.id).collect();
    let stack_info = Some((titles, pseudo_ids, view.focused));
    if matches!(style, BorderStyle::TmuxStyle) {
        // The tmux tab bar writes straight into the buffer at `strip`'s (already
        // buffer-local) position and needs no hit regions here: `cell_at`
        // hit-tests the strip itself via `tab_strip_layout`.
        let mut regions = HitRegions::default();
        draw_tmux_tab_bar(
            buf,
            Rect {
                x: bx as u16,
                y: by as u16,
                width: strip.width,
                height: 1,
            },
            &stack_info,
            mode,
            &mut regions,
            theme,
        );
        return;
    }
    // Always the focused colour: the strip belongs to the focused cell. Said
    // through the shared rule rather than by naming the theme role.
    let border_fg = crate::server::compositor::border_fg(theme, true);
    let cells = build_top_border_content(
        &stack_info,
        view.focused_id(),
        &border_fg,
        mode,
        width,
        theme,
    );
    for (i, cell) in cells.into_iter().enumerate() {
        if i >= width {
            break;
        }
        put(buf, by, bx + i, cell);
    }
}

/// Draw `text` centered (horizontally and vertically) inside the interior
/// rect `(ix, iy, iw, ih)`, clipped to the interior width. Used for the
/// waiting / disconnected / empty-view placeholders.
pub(crate) fn draw_centered(
    buf: &mut [Vec<RenderCell>],
    ix: usize,
    iy: usize,
    iw: usize,
    ih: usize,
    text: &str,
) {
    if iw == 0 || ih == 0 {
        return;
    }
    let chars: Vec<char> = text.chars().take(iw).collect();
    let start_x = ix + (iw - chars.len()) / 2;
    let mid_y = iy + ih / 2;
    for (i, ch) in chars.into_iter().enumerate() {
        put(
            buf,
            mid_y,
            start_x + i,
            RenderCell {
                c: ch,
                ..RenderCell::default()
            },
        );
    }
}

// ---------------------------------------------------------------------------
// Status bar
// ---------------------------------------------------------------------------

/// Write `s` into `row` starting at column `x` (clamped to `cols`), styled with
/// `fg`/`bg`/`bold`. Returns the column just past the written text.
fn put_str(
    row: &mut [RenderCell],
    mut x: usize,
    cols: usize,
    s: &str,
    fg: &CellColor,
    bg: &CellColor,
    bold: bool,
) -> usize {
    for ch in s.chars() {
        if x < cols && x < row.len() {
            row[x] = RenderCell {
                c: ch,
                fg: fg.clone(),
                bg: bg.clone(),
                bold,
                ..RenderCell::default()
            };
        }
        x += 1;
    }
    x
}

/// Why "go to tab" cannot leave the View for its focused cell, with what the
/// refusal's notice and log line name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GotoRefusal {
    NoCell,
    Pending {
        kind: CellPending,
        cell: CellId,
        conn: ConnId,
    },
    Exited {
        conn: ConnId,
        pane_id: PaneId,
    },
    NotConnected(ConnId),
}

impl GotoRefusal {
    /// The refusal in a notice's words, without the name of what was refused.
    pub fn reason(&self) -> String {
        match self {
            GotoRefusal::NoCell => "this view has no cells".to_string(),
            GotoRefusal::Pending {
                kind: CellPending::Dormant,
                ..
            } => "session not restored".to_string(),
            GotoRefusal::Pending {
                kind: CellPending::Unverified,
                conn,
                ..
            } => format!("{} not checked yet", conn_label(conn)),
            GotoRefusal::Exited { .. } => "pane closed".to_string(),
            GotoRefusal::NotConnected(ConnId::Local) => "local server not connected".to_string(),
            GotoRefusal::NotConnected(ConnId::Remote(name)) => {
                format!("remote {name} not connected")
            }
        }
    }
}

/// How a connection is named in a notice.
pub fn conn_label(conn: &ConnId) -> String {
    match conn {
        ConnId::Local => "local".to_string(),
        ConnId::Remote(name) => name.clone(),
    }
}

/// The cell "go to tab" acts on: the focused cell of `view`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GotoCell {
    pub cell: CellId,
    pub conn: ConnId,
    pub pane_id: PaneId,
}

/// Whether "go to tab" may ask `view`'s focused cell's server where its pane
/// lives. Every refusal is decided here, before anything is sent, in the order
/// the variants are listed: a pending cell is pending whatever its connection
/// says. A session-visible cell is not refused: its tab is where the user would
/// want to go.
pub fn goto_cell_target(
    view: &ClientView,
    remote_connected: impl Fn(&str) -> bool,
) -> Result<GotoCell, GotoRefusal> {
    goto_cell_target_at(view, view.focused, remote_connected)
}

/// [`goto_cell_target`] for the cell at index `idx`, focused or not.
pub fn goto_cell_target_at(
    view: &ClientView,
    idx: usize,
    remote_connected: impl Fn(&str) -> bool,
) -> Result<GotoCell, GotoRefusal> {
    let cell = view.cells.get(idx).ok_or(GotoRefusal::NoCell)?;
    if let Some(kind) = cell.pending {
        return Err(GotoRefusal::Pending {
            kind,
            cell: cell.id,
            conn: cell.conn.clone(),
        });
    }
    if cell.exited {
        return Err(GotoRefusal::Exited {
            conn: cell.conn.clone(),
            pane_id: cell.pane_id,
        });
    }
    let remote_down = matches!(&cell.conn, ConnId::Remote(name) if !remote_connected(name));
    if cell.disconnected || cell.unavailable.is_some() || remote_down {
        return Err(GotoRefusal::NotConnected(cell.conn.clone()));
    }
    Ok(GotoCell {
        cell: cell.id,
        conn: cell.conn.clone(),
        pane_id: cell.pane_id,
    })
}

/// What the context menu of cell `idx` offers, or `None` with no such cell.
/// `blocked` is the reason the cell has no pane to go to or close, the same
/// refusal "go to tab" gives.
pub fn cell_menu_facts(
    view: &ClientView,
    idx: usize,
    remote_connected: impl Fn(&str) -> bool,
) -> Option<ViewCellFacts> {
    let cell = view.cells.get(idx)?;
    Some(ViewCellFacts {
        view: view.id,
        cell: cell.id,
        zoomed: view.zoom.is_some() && view.focused == idx,
        zoom_mode: view.zoom_mode,
        monocle: view.is_monocle(),
        blocked: goto_cell_target_at(view, idx, remote_connected)
            .err()
            .map(|r| r.reason()),
    })
}

/// Where a menu opened for cell `idx` by key is anchored: the top-left of the
/// cell's interior, or of its rect when it has none. `None` when the layout
/// does not place the cell.
pub fn cell_menu_anchor(
    view: &ClientView,
    area: Rect,
    idx: usize,
    style: &BorderStyle,
) -> Option<(u16, u16)> {
    let rect = cell_rects(view, area).get(idx).copied().flatten()?;
    let inner = cell_content_rect(view, idx, rect, style);
    Some(if inner.width == 0 || inner.height == 0 {
        (rect.x, rect.y)
    } else {
        (inner.x, inner.y)
    })
}

/// What a right press at `(x, y)` in the View's area does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewRightPress {
    /// Open the menu of cell `cell` here and now.
    Menu {
        cell: usize,
    },
    /// Ask the pane's server, at content coordinates `(x, y)`: its application
    /// takes the press if it tracks the mouse, and the menu opens otherwise.
    Ask {
        cell: usize,
        x: u16,
        y: u16,
    },
    Nothing,
}

/// The decision for a right press in a View. Only the pane's own server knows
/// whether its application tracks the mouse, so a press on live content is a
/// question for it; a border, a cell with no live content and a `forced`
/// press are answered here. The Monocle strip has no menu.
pub fn view_right_press(
    view: &ClientView,
    area: Rect,
    x: u16,
    y: u16,
    style: &BorderStyle,
    theme: &CompositorTheme,
    forced: bool,
) -> ViewRightPress {
    let Some(cell) = cell_at(view, area, x, y, style, theme) else {
        return ViewRightPress::Nothing;
    };
    let in_float = float_box(view, area).is_some_and(|r| rect_holds(r, x, y));
    if !in_float && monocle_strip_rect(view, area).is_some_and(|r| rect_holds(r, x, y)) {
        return ViewRightPress::Nothing;
    }
    if forced {
        return ViewRightPress::Menu { cell };
    }
    match cell_content_at(view, area, x, y, style) {
        Some((idx, cx, cy)) if idx == cell => ViewRightPress::Ask { cell, x: cx, y: cy },
        _ => ViewRightPress::Menu { cell },
    }
}

/// The fewest columns a notice keeps before the layout name is dropped for it.
pub const NOTICE_MIN_COLS: usize = 8;

/// How long a [`ViewNotice`] stays on the bar when nothing clears it sooner.
pub const VIEW_NOTICE_TTL: std::time::Duration = std::time::Duration::from_secs(4);

/// A short message on one View's client-drawn bar, until `until`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ViewNotice {
    pub view: ViewId,
    pub text: String,
    pub until: std::time::Instant,
}

fn fit_with_ellipsis(text: &str, room: usize) -> String {
    if text.chars().count() <= room {
        return text.to_string();
    }
    if room == 0 {
        return String::new();
    }
    let mut out: String = text.chars().take(room - 1).collect();
    out.push('\u{2026}');
    out
}

/// The view's status bar as one row `cols` wide, laid out by
/// [`draw_status_bar`]. For the client's own full-width bar; see
/// `chrome::geometry::status_bar_owned`.
#[allow(clippy::too_many_arguments)]
pub fn status_bar_row(
    mode: &str,
    view_name: &str,
    cell_title: Option<&str>,
    layout_name: &str,
    notice: Option<&str>,
    cols: u16,
    theme: &CompositorTheme,
) -> Vec<RenderCell> {
    let mut buf = vec![vec![RenderCell::default(); cols as usize]];
    let area = Rect {
        x: 0,
        y: 0,
        width: cols,
        height: 1,
    };
    draw_status_bar(
        &mut buf,
        area,
        mode,
        view_name,
        cell_title,
        layout_name,
        notice,
        theme,
    );
    buf.pop().unwrap_or_default()
}

/// Draw the view's status bar on the LAST row of `area` (the row reserved by
/// [`cells_area`]). Mirrors the normal (server) status bar's left/right layout:
/// the input `mode` (`[NORMAL]`, themed like the real bar), the `view_name`,
/// the focused `cell_title` (`session / tab`, host-prefixed for remotes), and
/// the `layout_name` (`bsp`, `master`, `master_left`, `master_right`,
/// `monocle`, `grid`, `columns`, `rows` or `custom`) right-aligned.
///
/// Takes an already-resolved [`CompositorTheme`] so the colors match the normal
/// bar exactly (built from the same `ThemeConfig`).
///
/// A `notice` takes the place of the view name and cell title, cut with `…`
/// to the columns left between the mode and the layout name; the layout name
/// goes first when fewer than [`NOTICE_MIN_COLS`] would be left.
#[allow(clippy::too_many_arguments)]
pub fn draw_status_bar(
    buf: &mut [Vec<RenderCell>],
    area: Rect,
    mode: &str,
    view_name: &str,
    cell_title: Option<&str>,
    layout_name: &str,
    notice: Option<&str>,
    theme: &CompositorTheme,
) {
    let cols = area.width as usize;
    if cols == 0 || area.height == 0 {
        return;
    }
    let bar_row = (area.height - 1) as usize;
    let row = match buf.get_mut(bar_row) {
        Some(r) => r,
        None => return,
    };

    // Fill the bar background.
    let end = cols.min(row.len());
    for slot in row.iter_mut().take(end) {
        *slot = RenderCell {
            c: ' ',
            fg: theme.status_bar_fg.clone(),
            bg: theme.status_bar_bg.clone(),
            ..RenderCell::default()
        };
    }

    // Left side: [MODE] view_name │ cell_title
    let (mode_fg, mode_bg) = theme.mode_colors(mode);
    let mut x = 0;
    x = put_str(
        row,
        x,
        cols,
        &format!(" [{mode}] "),
        &mode_fg,
        &mode_bg,
        true,
    );
    if let Some(notice) = notice {
        let mut segments = status_right_segments(None, layout_name, theme);
        let right: usize = segments.iter().map(|s| s.text.chars().count()).sum();
        // One spare column: `draw_right_segments` drops a right side that
        // touches the left content.
        let mut room = cols.saturating_sub(x + right + 1);
        if room < NOTICE_MIN_COLS {
            segments.clear();
            room = cols.saturating_sub(x);
        }
        let text = fit_with_ellipsis(&format!(" {notice} "), room);
        x = put_str(
            row,
            x,
            cols,
            &text,
            &theme.status_bar_fg,
            &theme.status_bar_bg,
            true,
        );
        draw_right_segments(row, cols, x, &segments);
        return;
    }
    x = put_str(
        row,
        x,
        cols,
        &format!(" {view_name} "),
        &theme.session_name_fg,
        &theme.status_bar_bg,
        false,
    );
    x = put_str(
        row,
        x,
        cols,
        "\u{2502}",
        &theme.separator_fg,
        &theme.status_bar_bg,
        false,
    );
    if let Some(title) = cell_title {
        x = put_str(
            row,
            x,
            cols,
            &format!(" {title} "),
            &theme.status_bar_fg,
            &theme.status_bar_bg,
            false,
        );
    }

    // Right side: built and painted by the SERVER's own status-bar helpers, so
    // the layout indicator is styled exactly as a normal tab's -- including the
    // "drop it rather than overlap the left content" rule. It used to be drawn
    // here in `session_name_fg` + bold, which visibly changed the indicator the
    // moment you entered a view.
    let segments = status_right_segments(None, layout_name, theme);
    draw_right_segments(row, cols, x, &segments);
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_view_missing_from_the_cache_is_gone() {
        assert_eq!(resolve_view_entry([4, 7], Some(0), 9), ViewEntry::Gone);
        assert_eq!(resolve_view_entry([], None, 4), ViewEntry::Gone);
    }

    #[test]
    fn the_displayed_view_is_on_screen_and_any_other_is_entered() {
        assert_eq!(
            resolve_view_entry([4, 7], Some(1), 7),
            ViewEntry::OnScreen(1)
        );
        assert_eq!(resolve_view_entry([4, 7], Some(1), 4), ViewEntry::Enter(0));
        assert_eq!(resolve_view_entry([4, 7], None, 7), ViewEntry::Enter(1));
    }

    #[test]
    fn entry_resolves_by_id_after_the_cache_reorders() {
        // The requester saw view 7 at index 1; the cache now holds it at 0.
        assert_eq!(resolve_view_entry([7, 9], None, 7), ViewEntry::Enter(0));
    }

    fn name_info(title: Option<&str>) -> crate::protocol::PaneNameInfo {
        crate::protocol::PaneNameInfo {
            custom: None,
            title: title.map(str::to_string),
            command: "claude".into(),
            tab_index: 1,
            cwd: Some("remux".into()),
        }
    }

    #[test]
    fn cell_label_leads_with_the_pane_name() {
        let info = name_info(Some("Fix the bug"));
        assert_eq!(
            cell_label(&ConnId::Local, "main", "Tab 2", Some(&info), None).as_deref(),
            Some("Fix the bug \u{b7} main / Tab 2")
        );
        let untitled = name_info(None);
        assert_eq!(
            cell_label(
                &ConnId::Remote("mini".into()),
                "main",
                "Tab 2",
                Some(&untitled),
                None
            )
            .as_deref(),
            Some("claude \u{b7} mini: main / Tab 2")
        );
    }

    #[test]
    fn cell_label_with_a_template_is_the_template_alone() {
        let info = name_info(Some("Fix the bug"));
        assert_eq!(
            cell_label(
                &ConnId::Remote("mini".into()),
                "main",
                "Tab 2",
                Some(&info),
                Some("{host}/{session}/{tab} {command}: {title} {cwd}")
            )
            .as_deref(),
            Some("mini/main/1 claude: Fix the bug remux")
        );
    }

    #[test]
    fn cell_label_prefers_a_custom_name_and_tolerates_an_old_server() {
        let mut info = name_info(Some("Fix the bug"));
        info.custom = Some("api".into());
        assert_eq!(
            cell_label(
                &ConnId::Local,
                "main",
                "Tab 2",
                Some(&info),
                Some("{title}")
            )
            .as_deref(),
            Some("api")
        );
        assert_eq!(
            cell_label(&ConnId::Local, "main", "Tab 2", None, None).as_deref(),
            Some("main / Tab 2")
        );
        assert_eq!(cell_label(&ConnId::Local, "", "", Some(&info), None), None);
    }
    use crate::server::compositor::TabStripEntry;
    use crate::server::layout::{
        all_pane_ids, find_neighbor, relocate_pane_to_edge, Direction, GridLayout, MonocleLayout,
        RowsLayout,
    };

    fn area(w: u16, h: u16) -> Rect {
        Rect {
            x: 0,
            y: 0,
            width: w,
            height: h,
        }
    }

    /// Default compositor theme + `NORMAL` mode, for the tests that don't care
    /// about the strip's active-tab color.
    fn tt() -> CompositorTheme {
        CompositorTheme::default()
    }

    /// The default border style (rounded zellij boxes), used by every test that
    /// isn't specifically about the tmux-style rendering.
    fn zj() -> BorderStyle {
        BorderStyle::ZellijStyle
    }

    /// The alternative (tmux) border style: no per-cell box, minimal dividers.
    fn tmx() -> BorderStyle {
        BorderStyle::TmuxStyle
    }

    fn gridv() -> LayoutMode {
        LayoutMode::Grid(GridLayout)
    }

    fn monoclev() -> LayoutMode {
        LayoutMode::Monocle(MonocleLayout)
    }

    /// A snapshot filled with a single marker char.
    fn snap_filled(cols: u16, rows: u16, marker: char) -> PaneSnapshot {
        let cell = RenderCell {
            c: marker,
            ..RenderCell::default()
        };
        PaneSnapshot {
            cols,
            rows,
            cells: vec![vec![cell; cols as usize]; rows as usize],
            cursor_x: 0,
            cursor_y: 0,
            cursor_visible: false,
            application_cursor_keys: false,
            bracketed_paste: false,
            session_visible: false,
        }
    }

    fn cell_with(pane_id: PaneId, snapshot: Option<PaneSnapshot>) -> ViewCell {
        // In tests the stable id mirrors the pane id (tests use distinct pane
        // ids), so tree keys stay unique.
        ViewCell {
            id: pane_id,
            exited: false,
            conn: ConnId::Local,
            pane_id,
            snapshot,
            disconnected: false,
            unavailable: None,
            pending: None,
            title: None,
        }
    }

    /// Build a `ClientView` directly from a list of cells (test-only). Cells keep
    /// their own `id`s (see `cell_with`), so `custom_tree` stays `None` and rects
    /// come from the automatic layout.
    fn view_of(cells: Vec<ViewCell>, layout: LayoutMode, focused: usize) -> ClientView {
        ClientView {
            id: 0,
            name: "v".into(),
            cells,
            layout,
            focused,
            custom_tree: None,
            zoom: None,
            zoom_mode: ZoomMode::Fullscreen,
            float_pct: (90, 90),
        }
    }

    /// A view of `n` fresh cells (pane ids `1..=n`) in `layout`, focused on
    /// `focused`. Used by the geometry tests that previously called `cell_rects`
    /// with a bare `(layout, focused, n)`.
    fn view_n(n: usize, layout: LayoutMode, focused: usize) -> ClientView {
        let cells: Vec<ViewCell> = (1..=n as PaneId).map(|id| cell_with(id, None)).collect();
        view_of(cells, layout, focused)
    }

    // -- Go to tab ------------------------------------------------------------

    fn goto(view: &ClientView, connected: bool) -> Result<GotoCell, GotoRefusal> {
        goto_cell_target(view, |_| connected)
    }

    fn one_cell(edit: impl FnOnce(&mut ViewCell)) -> ClientView {
        let mut cell = cell_with(7, None);
        cell.id = 3;
        edit(&mut cell);
        view_of(vec![cell], gridv(), 0)
    }

    fn mini() -> ConnId {
        ConnId::Remote("mini".to_string())
    }

    // -- The cell menu ---------------------------------------------------------

    #[test]
    fn a_refusal_reads_as_the_notice_words_for_each_kind() {
        let cases = [
            (GotoRefusal::NoCell, "this view has no cells"),
            (
                GotoRefusal::Pending {
                    kind: CellPending::Dormant,
                    cell: 1,
                    conn: ConnId::Local,
                },
                "session not restored",
            ),
            (
                GotoRefusal::Pending {
                    kind: CellPending::Unverified,
                    cell: 1,
                    conn: mini(),
                },
                "mini not checked yet",
            ),
            (
                GotoRefusal::Exited {
                    conn: ConnId::Local,
                    pane_id: 2,
                },
                "pane closed",
            ),
            (
                GotoRefusal::NotConnected(ConnId::Local),
                "local server not connected",
            ),
            (
                GotoRefusal::NotConnected(mini()),
                "remote mini not connected",
            ),
        ];
        for (refusal, want) in cases {
            assert_eq!(refusal.reason(), want);
        }
    }

    #[test]
    fn menu_facts_name_the_cell_its_zoom_and_why_it_is_blocked() {
        let mut v = view_n(3, gridv(), 0);
        v.id = 5;
        v.zoom_mode = ZoomMode::Float;
        v.cells[2].exited = true;
        let f = cell_menu_facts(&v, 1, |_| true).expect("facts");
        assert_eq!(
            f,
            ViewCellFacts {
                view: 5,
                cell: 2,
                zoomed: false,
                zoom_mode: ZoomMode::Float,
                monocle: false,
                blocked: None,
            }
        );
        assert_eq!(
            cell_menu_facts(&v, 2, |_| true).unwrap().blocked.as_deref(),
            Some("pane closed")
        );
        assert!(cell_menu_facts(&v, 3, |_| true).is_none());
        v.zoom = Some(ZoomMode::Float);
        assert!(cell_menu_facts(&v, 0, |_| true).unwrap().zoomed);
        assert!(
            !cell_menu_facts(&v, 1, |_| true).unwrap().zoomed,
            "only the zoomed cell"
        );
        let mut m = view_n(2, monoclev(), 0);
        assert!(cell_menu_facts(&m, 0, |_| true).unwrap().monocle);
        m.custom_tree = Some(m.auto_tree());
        assert!(
            !cell_menu_facts(&m, 0, |_| true).unwrap().monocle,
            "a custom tree is not Monocle"
        );
    }

    #[test]
    fn with_another_cell_floated_each_zoom_row_zooms_in_the_mode_it_names() {
        use crate::client::context_menu::{view_cell_items, MenuAction, ViewCellOp};
        let mut v = view_n(2, gridv(), 0);
        v.zoom = Some(ZoomMode::Float);
        v.zoom_mode = ZoomMode::Float;
        let f = cell_menu_facts(&v, 1, |_| true).expect("facts");
        assert!(!f.zoomed);
        let items = view_cell_items(&f, &|_| None);
        for item in items.iter().take(2) {
            let MenuAction::ViewCell {
                op: ViewCellOp::Zoom(mode),
                ..
            } = item.action
            else {
                panic!("not a zoom row: {item:?}");
            };
            let named = match item.label.as_str() {
                "Float zoom" => ZoomMode::Float,
                "Fullscreen zoom" => ZoomMode::Fullscreen,
                other => panic!("unexpected row {other}"),
            };
            assert_eq!(mode, Some(named), "{}", item.label);
        }
    }

    #[test]
    fn a_key_menu_anchors_at_the_cells_interior_in_either_style() {
        let v = view_n(2, gridv(), 1);
        let rect = cell_rects(&v, area(80, 24))[1].unwrap();
        assert_eq!(
            cell_menu_anchor(&v, area(80, 24), 1, &zj()),
            Some((rect.x + 1, rect.y + 1))
        );
        assert_eq!(
            cell_menu_anchor(&v, area(80, 24), 1, &tmx()),
            Some((rect.x, rect.y))
        );
        let m = view_n(2, monoclev(), 0);
        assert_eq!(
            cell_menu_anchor(&m, area(80, 24), 1, &zj()),
            None,
            "a hidden cell"
        );
    }

    fn live_view(n: usize, layout: LayoutMode, focused: usize) -> ClientView {
        let cells = (1..=n as PaneId)
            .map(|id| cell_with(id, Some(snap_filled(80, 30, 'x'))))
            .collect();
        view_of(cells, layout, focused)
    }

    fn press(v: &ClientView, x: u16, y: u16, forced: bool) -> ViewRightPress {
        view_right_press(v, area(80, 24), x, y, &zj(), &tt(), forced)
    }

    #[test]
    fn a_right_press_on_content_asks_and_on_a_border_opens_the_menu() {
        let v = live_view(2, gridv(), 0);
        let rect = cell_rects(&v, area(80, 24))[1].unwrap();
        let (cx, cy) = (rect.x + 3, rect.y + 2);
        let (col, row) = cell_content_pos(&v, area(80, 24), 1, cx, cy, &zj()).unwrap();
        assert_eq!(
            press(&v, cx, cy, false),
            ViewRightPress::Ask {
                cell: 1,
                x: col,
                y: row
            }
        );
        assert_eq!(
            press(&v, rect.x, rect.y + 2, false),
            ViewRightPress::Menu { cell: 1 }
        );
        assert_eq!(press(&v, cx, cy, true), ViewRightPress::Menu { cell: 1 });
        assert_eq!(
            press(&v, 79, 23, false),
            ViewRightPress::Nothing,
            "the bar row"
        );
    }

    #[test]
    fn a_right_press_on_a_cell_with_no_live_content_opens_the_menu() {
        let edits: [fn(&mut ViewCell); 6] = [
            |c| c.exited = true,
            |c| c.disconnected = true,
            |c| c.unavailable = Some("x".into()),
            |c| c.pending = Some(CellPending::Dormant),
            |c| c.snapshot = None,
            |c| c.snapshot.as_mut().unwrap().session_visible = true,
        ];
        for edit in edits {
            let mut v = live_view(2, gridv(), 0);
            edit(&mut v.cells[1]);
            let rect = cell_rects(&v, area(80, 24))[1].unwrap();
            assert_eq!(
                press(&v, rect.x + 3, rect.y + 2, false),
                ViewRightPress::Menu { cell: 1 }
            );
        }
    }

    #[test]
    fn a_right_press_on_the_monocle_strip_does_nothing() {
        let v = live_view(2, monoclev(), 0);
        let strip = monocle_strip_rect(&v, area(80, 24)).unwrap();
        assert_eq!(
            press(&v, strip.x + 2, strip.y, false),
            ViewRightPress::Nothing
        );
        assert_eq!(
            press(&v, strip.x + 2, strip.y, true),
            ViewRightPress::Nothing
        );
        let rect = cell_rects(&v, area(80, 24))[0].unwrap();
        assert!(matches!(
            press(&v, rect.x + 3, rect.y + 2, false),
            ViewRightPress::Ask { cell: 0, .. }
        ));
    }

    #[test]
    fn a_right_press_in_a_float_box_is_the_floated_cells_over_the_tile_beneath() {
        let mut v = live_view(2, gridv(), 1);
        v.zoom = Some(ZoomMode::Float);
        let tile0 = layout_rects(&v, area(80, 24))[0].unwrap();
        let fbox = float_box(&v, area(80, 24)).unwrap();
        let (x, y) = (fbox.x + 2, fbox.y + 2);
        assert!(
            rect_holds(tile0, x, y),
            "the point is over cell 0's tile too"
        );
        assert!(matches!(
            press(&v, x, y, false),
            ViewRightPress::Ask { cell: 1, .. }
        ));
        assert_eq!(
            press(&v, fbox.x, fbox.y + 1, false),
            ViewRightPress::Menu { cell: 1 }
        );
    }

    #[test]
    fn goto_refuses_a_view_with_no_cell() {
        assert_eq!(
            goto(&view_of(vec![], gridv(), 0), true),
            Err(GotoRefusal::NoCell)
        );
    }

    #[test]
    fn goto_refuses_a_pending_cell_of_either_kind() {
        for pending in [CellPending::Dormant, CellPending::Unverified] {
            let v = one_cell(|c| c.pending = Some(pending));
            assert_eq!(
                goto(&v, true),
                Err(GotoRefusal::Pending {
                    kind: pending,
                    cell: 3,
                    conn: ConnId::Local
                })
            );
        }
    }

    #[test]
    fn goto_refuses_an_exited_cell() {
        let v = one_cell(|c| c.exited = true);
        assert_eq!(
            goto(&v, true),
            Err(GotoRefusal::Exited {
                conn: ConnId::Local,
                pane_id: 7
            })
        );
    }

    #[test]
    fn goto_refuses_a_cell_it_cannot_reach() {
        let disconnected = one_cell(|c| c.disconnected = true);
        assert_eq!(
            goto(&disconnected, true),
            Err(GotoRefusal::NotConnected(ConnId::Local))
        );
        let unavailable = one_cell(|c| c.unavailable = Some("not connected: mini".into()));
        assert_eq!(
            goto(&unavailable, true),
            Err(GotoRefusal::NotConnected(ConnId::Local))
        );
        let remote = one_cell(|c| c.conn = mini());
        assert_eq!(goto(&remote, false), Err(GotoRefusal::NotConnected(mini())));
    }

    #[test]
    fn goto_accepts_healthy_local_remote_and_session_visible_cells() {
        let local = one_cell(|_| {});
        let want = |conn| GotoCell {
            cell: 3,
            conn,
            pane_id: 7,
        };
        assert_eq!(
            goto(&local, false),
            Ok(want(ConnId::Local)),
            "a local cell needs no remote"
        );
        let remote = one_cell(|c| c.conn = mini());
        assert_eq!(goto(&remote, true), Ok(want(mini())));
        let mut snap = snap_filled(2, 2, 'x');
        snap.session_visible = true;
        let visible = one_cell(|c| c.snapshot = Some(snap));
        assert!(visible.cells[0].is_session_visible());
        assert_eq!(goto(&visible, true), Ok(want(ConnId::Local)));
    }

    #[test]
    fn goto_reports_pending_before_the_connection() {
        let v = one_cell(|c| {
            c.conn = mini();
            c.pending = Some(CellPending::Unverified);
            c.disconnected = true;
            c.exited = true;
        });
        assert_eq!(
            goto(&v, false),
            Err(GotoRefusal::Pending {
                kind: CellPending::Unverified,
                cell: 3,
                conn: mini()
            })
        );
    }

    #[test]
    fn goto_acts_on_the_focused_cell() {
        let mut v = view_of(vec![cell_with(1, None), cell_with(2, None)], gridv(), 1);
        v.cells[0].exited = true;
        assert_eq!(goto(&v, true).map(|g| g.pane_id), Ok(2));
    }

    // -- Mouse/visual mapping into a cell's content --------------------------

    fn floated(n: usize, layout: LayoutMode, focused: usize) -> ClientView {
        let mut v = view_n(n, layout, focused);
        v.zoom = Some(ZoomMode::Float);
        v.float_pct = (60, 50);
        v
    }

    #[test]
    fn a_float_moves_only_the_focused_cell_to_the_box() {
        let a = area(120, 40);
        let tiled = cell_rects(&view_n(2, gridv(), 1), a);
        let v = floated(2, gridv(), 1);
        let (rect, _) = float_zoom_box(cells_area(a), (60, 50));
        let rects = cell_rects(&v, a);
        assert_eq!(rects[0], tiled[0], "the other cell keeps its tile");
        assert_eq!(rects[1], Some(rect));
        assert_ne!(rects[1], tiled[1]);
    }

    #[test]
    fn a_float_demands_the_interior_of_a_tabs_box_under_either_style() {
        let a = area(120, 40);
        let v = floated(2, gridv(), 0);
        let (rect, interior) = float_zoom_box(cells_area(a), (60, 50));
        for style in [BorderStyle::ZellijStyle, BorderStyle::TmuxStyle] {
            assert_eq!(
                cell_content_rect(&v, 0, rect, &style),
                interior,
                "{style:?}"
            );
            assert_eq!(cell_style(&v, 1, &style), &style, "the other cell's style");
        }
    }

    #[test]
    fn a_click_in_the_box_lands_on_the_float_over_a_lower_cell() {
        let a = area(120, 40);
        let v = floated(2, gridv(), 1);
        let rect = float_box(&v, a).unwrap();
        let theme = CompositorTheme::default();
        let style = BorderStyle::ZellijStyle;
        let over_the_left_tile = (rect.x + 3, rect.y + 3);
        assert!(over_the_left_tile.0 < 60);
        let (x, y) = over_the_left_tile;
        assert_eq!(cell_at(&v, a, x, y, &style, &theme), Some(1));
        assert_eq!(cell_at(&v, a, 3, 3, &style, &theme), Some(0));
        assert_eq!(
            cell_at(&v, a, 115, 3, &style, &theme),
            None,
            "the empty slot"
        );
    }

    #[test]
    fn a_press_ends_a_float_only_outside_its_box() {
        let a = area(120, 40);
        let v = floated(2, gridv(), 0);
        let rect = float_box(&v, a).unwrap();
        assert!(!press_ends_float(&v, a, Some((rect.x, rect.y))));
        assert!(press_ends_float(&v, a, Some((rect.x - 1, rect.y))));
        assert!(press_ends_float(
            &v,
            a,
            Some((rect.x, rect.y + rect.height))
        ));
        assert!(press_ends_float(&v, a, None), "a press on a sidebar");

        let mut full = v.clone();
        full.zoom = Some(ZoomMode::Fullscreen);
        assert!(!press_ends_float(&full, a, Some((0, 0))));
        assert!(!press_ends_float(&full, a, None));
    }

    #[test]
    fn a_float_keeps_the_monocle_strip() {
        let a = area(80, 24);
        assert!(monocle_strip_rect(&floated(2, monoclev(), 0), a).is_some());
    }

    #[test]
    fn a_float_paints_the_other_cell_a_frame_in_the_slot_and_nothing_under_the_box() {
        let a = area(120, 40);
        let cells = vec![
            cell_with(1, Some(snap_filled(58, 37, 'A'))),
            cell_with(2, Some(snap_filled(5, 2, 'B'))),
        ];
        let mut v = view_of(cells, gridv(), 1);
        v.zoom = Some(ZoomMode::Float);
        v.float_pct = (60, 50);
        let buf = composite(
            &v,
            a,
            &CompositorTheme::default(),
            "NORMAL",
            &BorderStyle::TmuxStyle,
        );
        let rect = float_box(&v, a).unwrap();
        assert_eq!(buf[0][0].c, 'A', "the other cell is still drawn");
        assert_eq!(
            buf[rect.y as usize][rect.x as usize].c, '╭',
            "tmux style too"
        );
        assert_eq!(buf[rect.y as usize + 1][rect.x as usize + 1].c, 'B');
        assert_eq!(
            buf[rect.y as usize + 3][rect.x as usize + 1].c,
            ' ',
            "the other cell's tile does not show through the box"
        );
    }

    /// A snapshot whose row `r` is the digit `r % 10`, so a mapped row is
    /// identifiable from the character it addresses.
    fn snap_numbered(cols: u16, rows: u16) -> PaneSnapshot {
        let cells = (0..rows as usize)
            .map(|r| {
                vec![
                    RenderCell {
                        c: char::from_digit((r % 10) as u32, 10).unwrap(),
                        ..RenderCell::default()
                    };
                    cols as usize
                ]
            })
            .collect();
        PaneSnapshot {
            cols,
            rows,
            cells,
            cursor_x: 0,
            cursor_y: 0,
            cursor_visible: false,
            application_cursor_keys: false,
            bracketed_paste: false,
            session_visible: false,
        }
    }

    /// A snapshot TALLER than the interior is bottom-anchored, so the first
    /// painted row is `sr - ih` -- the top of the pane is cut off. Getting this
    /// backwards shifts every selection by the overflow.
    #[test]
    fn cell_content_geometry_bottom_anchors_a_tall_snapshot() {
        let a = area(80, 25);
        let v = view_of(vec![cell_with(1, Some(snap_numbered(40, 100)))], gridv(), 0);
        let g = cell_content_geometry(&v, a, 0, &zj()).expect("geometry");
        let ih = cell_content_rect(&v, 0, area(80, 24), &zj()).height as usize;
        assert_eq!(g.src_row0 as usize, 100 - ih);
        assert_eq!(g.rows as usize, ih);
        // The top painted row maps to the first row actually shown.
        let (_, row) = cell_content_pos(&v, a, 0, g.origin.0, g.origin.1, &zj()).unwrap();
        assert_eq!(row, g.src_row0);
    }

    /// A snapshot SHORTER than the interior is TOP-aligned with blank rows
    /// below (`draw_cell`'s loop breaks past the snapshot), not floated to the
    /// bottom -- so the first painted row is source row 0.
    #[test]
    fn cell_content_geometry_top_aligns_a_short_snapshot() {
        let a = area(80, 25);
        let v = view_of(vec![cell_with(1, Some(snap_numbered(40, 5)))], gridv(), 0);
        let g = cell_content_geometry(&v, a, 0, &zj()).expect("geometry");
        assert_eq!(g.src_row0, 0);
        assert_eq!(g.rows, 5, "only the rows that exist are content");
        let (_, row) = cell_content_pos(&v, a, 0, g.origin.0, g.origin.1, &zj()).unwrap();
        assert_eq!(row, 0);
        // A point below the content clamps to the last existing row, never past.
        let (_, row) = cell_content_pos(&v, a, 0, g.origin.0, g.origin.1 + 50, &zj()).unwrap();
        assert_eq!(row, 4);
    }

    /// A drag routinely leaves the cell; the point must clamp INTO the anchor
    /// cell rather than escape it, which is what keeps a gesture bound to the
    /// cell it started in (and what turns a run past the edge into a scroll).
    #[test]
    fn cell_content_pos_clamps_a_point_outside_the_cell() {
        let a = area(80, 25);
        let v = view_of(vec![cell_with(1, Some(snap_numbered(40, 10)))], gridv(), 0);
        let g = cell_content_geometry(&v, a, 0, &zj()).unwrap();
        let (col, row) = cell_content_pos(&v, a, 0, 0, 0, &zj()).unwrap();
        assert_eq!(
            (col, row),
            (0, g.src_row0),
            "above/left clamps to the origin"
        );
        let (col, row) = cell_content_pos(&v, a, 0, 500, 500, &zj()).unwrap();
        assert_eq!(col, g.cols - 1);
        assert_eq!(row, g.src_row0 + g.rows - 1);
    }

    /// Borders are chrome: a press on one must not start a selection.
    #[test]
    fn cell_content_at_rejects_the_border_but_accepts_the_interior() {
        let a = area(80, 25);
        let v = view_of(vec![cell_with(1, Some(snap_numbered(40, 10)))], gridv(), 0);
        let rect = cell_rects(&v, a)[0].unwrap();
        assert_eq!(cell_content_at(&v, a, rect.x, rect.y, &zj()), None);
        let g = cell_content_geometry(&v, a, 0, &zj()).unwrap();
        assert_eq!(
            cell_content_at(&v, a, g.origin.0, g.origin.1, &zj()),
            Some((0, 0, g.src_row0))
        );
    }

    /// A cell with nothing to select (no snapshot, or the "Active in session"
    /// placeholder) yields no content mapping at all.
    #[test]
    fn cell_content_geometry_none_without_selectable_content() {
        let a = area(80, 25);
        let v = view_of(vec![cell_with(1, None)], gridv(), 0);
        assert!(cell_content_geometry(&v, a, 0, &zj()).is_none());
        let mut snap = snap_numbered(40, 10);
        snap.session_visible = true;
        let v = view_of(vec![cell_with(1, Some(snap))], gridv(), 0);
        assert!(cell_content_geometry(&v, a, 0, &zj()).is_none());
    }

    /// Bug B: Visual mode must scope to the FOCUSED cell. With four cells in a
    /// Grid and the focus on a RIGHT-hand one, the scope rect has to sit in that
    /// cell -- the symptom was a rect belonging to the foreground session, which
    /// put the cursor in the left-hand cell.
    #[test]
    fn focused_cell_visual_scope_follows_the_focused_cell() {
        let a = area(120, 40);
        let cells: Vec<ViewCell> = (1..=4)
            .map(|id| cell_with(id, Some(snap_numbered(60, 20))))
            .collect();
        let rects: Vec<Rect> = cell_rects(&view_of(cells.clone(), gridv(), 0), a)
            .into_iter()
            .flatten()
            .collect();
        // The cell furthest to the right is the user's "focused on the right one".
        let right = rects
            .iter()
            .enumerate()
            .max_by_key(|(_, r)| r.x)
            .map(|(i, _)| i)
            .unwrap();
        let v = view_of(cells, gridv(), right);
        let (ox, oy, cols, rows, cc, cr) = focused_cell_visual_scope(&v, a, &zj()).expect("scope");
        let rect = rects[right];
        assert!(ox > rect.x - 1 && ox + cols <= rect.x + rect.width);
        assert!(oy >= rect.y && oy + rows <= rect.y + rect.height);
        // The cursor is expressed relative to the origin and stays inside.
        assert!(cc < cols && cr < rows);
        // ... and it is NOT in any other cell.
        for (i, other) in rects.iter().enumerate() {
            if i == right {
                continue;
            }
            let (x, y) = (ox + cc, oy + cr);
            let inside = x >= other.x
                && x < other.x + other.width
                && y >= other.y
                && y < other.y + other.height;
            assert!(!inside, "visual cursor landed in cell {i}");
        }
    }

    /// A focused cell showing a placeholder still scopes to ITS OWN interior --
    /// the selection is empty, but the cursor stays in the cell the user is
    /// looking at, which is the property Bug B broke.
    #[test]
    fn focused_cell_visual_scope_falls_back_to_the_interior() {
        let a = area(80, 25);
        let v = view_of(vec![cell_with(1, None)], gridv(), 0);
        let rect = cell_rects(&v, a)[0].unwrap();
        let (ox, oy, cols, rows, cc, cr) = focused_cell_visual_scope(&v, a, &zj()).expect("scope");
        assert_eq!((cc, cr), (0, 0));
        assert!(ox >= rect.x && oy >= rect.y);
        assert!(ox + cols <= rect.x + rect.width);
        assert!(oy + rows <= rect.y + rect.height);
    }

    // -- Prerequisite refactor: stable ids, custom_tree, layout_name ---------

    #[test]
    fn layout_name_is_custom_while_tree_present() {
        let mut v = view_n(2, gridv(), 0);
        assert_eq!(v.layout_name(), "grid");
        v.custom_tree = Some(v.auto_tree());
        assert_eq!(v.layout_name(), "custom");
    }

    #[test]
    fn cell_rects_maps_ids_after_index_shift() {
        // Stable ids mean a custom tree survives removing an earlier cell: the
        // remaining cells still resolve to rects by id, not by array position.
        let mut v = view_n(3, gridv(), 0);
        v.custom_tree = Some(v.auto_tree());
        let removed = v.cells.remove(0).id; // array indices now shift
        v.prune_from_tree(removed);
        v.clamp_focus();
        let rects = cell_rects(&v, area(120, 40));
        assert_eq!(rects.len(), 2);
        assert!(rects.iter().all(|r| r.is_some()), "both cells still placed");
    }

    // -- #3 Resize (custom_tree divider) -------------------------------------

    #[test]
    fn custom_tree_resize_moves_divider_and_flags_custom() {
        // 2-cell grid => vertical split, focused cell (id 1) is the first child.
        let mut v = view_n(2, gridv(), 0);
        let a = area(120, 40);
        let before = cell_rects(&v, a)[0].unwrap().width;
        // Seed a custom tree and apply the server's ResizeRight convention:
        // Vertical axis, +delta grows the focused (first) child.
        v.custom_tree = Some(v.auto_tree());
        let fid = v.focused_id();
        let changed = v
            .custom_tree
            .as_mut()
            .unwrap()
            .resize(fid, Direction::Vertical, 0.1);
        assert!(changed, "a grid split must be resizable");
        let after = cell_rects(&v, a)[0].unwrap().width;
        assert!(after > before, "divider moved right: {before} -> {after}");
        assert_eq!(v.layout_name(), "custom");
    }

    #[test]
    fn monocle_view_has_no_resizable_split() {
        // A Monocle view is a single stack: seeding a tree and resizing changes
        // nothing (so handle_view_command reverts the seed and stays automatic).
        let mut v = view_n(3, monoclev(), 1);
        v.custom_tree = Some(v.auto_tree());
        let fid = v.focused_id();
        let changed = v
            .custom_tree
            .as_mut()
            .unwrap()
            .resize(fid, Direction::Vertical, 0.1);
        assert!(!changed, "monocle stack has no split to resize");
    }

    // -- #4 Move (swap / relocate) -------------------------------------------

    #[test]
    fn custom_tree_relocate_flips_divider_down() {
        // 2 cells left/right; PaneMoveDown on the focused cell (no Down neighbor)
        // relocates it to the bottom edge, flipping the split vertical->horizontal.
        let mut v = view_n(2, gridv(), 0);
        v.custom_tree = Some(v.auto_tree());
        let fid = v.focused_id();
        let inner = cells_area(area(120, 40));
        assert!(
            find_neighbor(
                v.custom_tree.as_ref().unwrap(),
                inner,
                fid,
                FocusDirection::Down,
                0
            )
            .is_none(),
            "a left/right split has no Down neighbor"
        );
        let nt = relocate_pane_to_edge(v.custom_tree.as_ref().unwrap(), fid, FocusDirection::Down)
            .unwrap();
        v.custom_tree = Some(nt);
        let rects = cell_rects(&v, area(120, 40));
        let (r0, r1) = (rects[0].unwrap(), rects[1].unwrap());
        assert!(r0.y > r1.y, "focused cell (index 0) moved to the bottom");
        assert_eq!(r0.x, r1.x, "now a top/bottom split, same column");
    }

    #[test]
    fn custom_tree_move_swaps_with_neighbor() {
        // 2 cells left/right; PaneMoveRight on the left (focused) cell swaps it
        // with its right neighbor -> the cells trade rectangles.
        let mut v = view_n(2, gridv(), 0);
        v.custom_tree = Some(v.auto_tree());
        let fid = v.focused_id();
        let inner = cells_area(area(120, 40));
        let neighbor = find_neighbor(
            v.custom_tree.as_ref().unwrap(),
            inner,
            fid,
            FocusDirection::Right,
            0,
        )
        .expect("right neighbor exists");
        assert!(crate::server::layout::swap_panes(
            v.custom_tree.as_mut().unwrap(),
            fid,
            neighbor
        ));
        let rects = cell_rects(&v, area(120, 40));
        // Focused cell (index 0, id `fid`) is now on the RIGHT.
        assert!(rects[0].unwrap().x > rects[1].unwrap().x);
    }

    // -- #2 Zoom -------------------------------------------------------------

    #[test]
    fn zoom_shows_only_focused_full_cell_area() {
        let mut v = view_n(3, gridv(), 1);
        v.zoom = Some(ZoomMode::Fullscreen);
        let a = area(80, 24);
        let rects = cell_rects(&v, a);
        assert_eq!(rects[1], Some(cells_area(a)), "focused fills the cell area");
        assert!(rects[0].is_none() && rects[2].is_none(), "others hidden");
        // Only the focused snapshot is composited.
        let mut v2 = view_n(2, gridv(), 0);
        v2.cells[0].snapshot = Some(snap_filled(40, 10, 'A'));
        v2.cells[1].snapshot = Some(snap_filled(40, 10, 'B'));
        v2.zoom = Some(ZoomMode::Fullscreen);
        let buf = composite(&v2, a, &tt(), "NORMAL", &zj());
        let joined: String = buf.iter().flat_map(|r| r.iter().map(|c| c.c)).collect();
        assert!(joined.contains('A') && !joined.contains('B'));
    }

    #[test]
    fn zoom_suppresses_monocle_strip() {
        let mut v = view_n(3, monoclev(), 1);
        v.zoom = Some(ZoomMode::Fullscreen);
        assert!(monocle_strip_rect(&v, area(80, 24)).is_none());
    }

    // -- prune tree maintenance (test-only helper; splice/prune now server-owned)

    #[test]
    fn prune_from_tree_removes_then_clears() {
        let mut v = view_n(2, gridv(), 0);
        v.custom_tree = Some(v.auto_tree());
        let (id0, id1) = (v.cells[0].id, v.cells[1].id);
        v.prune_from_tree(id0);
        let ids = all_pane_ids(v.custom_tree.as_ref().unwrap());
        assert!(!ids.contains(&id0) && ids.contains(&id1));
        v.prune_from_tree(id1);
        assert!(v.custom_tree.is_none(), "emptied tree clears to automatic");
    }

    // -- #1 Monocle strip matches the regular stacked-pane strip -------------

    #[test]
    fn monocle_strip_uses_ascii_pipe_separator() {
        let mut cells: Vec<ViewCell> = (0..2).map(|id| cell_with(id, None)).collect();
        cells[0].title = Some("aa".into());
        cells[1].title = Some("bb".into());
        let view = view_of(cells, monoclev(), 0);
        let buf = composite(&view, area(80, 24), &tt(), "NORMAL", &zj());
        let row0: String = buf[0].iter().map(|c| c.c).collect();
        // The shared strip function separates tabs with an ASCII " | " (space
        // pipe space), NOT a box-drawing vertical bar.
        assert!(row0.contains(" | "), "ascii pipe separator: {row0:?}");
        assert!(
            !row0.contains('\u{2502}'),
            "strip must not use box-drawing '│': {row0:?}"
        );
    }

    #[test]
    fn monocle_strip_active_tab_has_mode_color_bg() {
        // The strip is rendered by the SAME `build_top_border_content` a normal
        // stacked pane uses: the ACTIVE (focused) tab is a mode-colored block
        // (bold, `theme.mode_colors(mode)` bg/fg), NOT a border/underline.
        let theme = tt();
        let mut cells: Vec<ViewCell> = (0..2).map(|id| cell_with(id, None)).collect();
        cells[0].title = Some("aa".into());
        cells[1].title = Some("bb".into());
        let view = view_of(cells, monoclev(), 0); // cell 0 focused/active
        let buf = composite(&view, area(80, 24), &theme, "NORMAL", &zj());
        let row0 = &buf[0];
        let (mode_fg, mode_bg) = theme.mode_colors("NORMAL");
        let apos = row0.iter().position(|c| c.c == 'a').unwrap();
        assert_eq!(row0[apos].bg, mode_bg, "active tab bg = mode color block");
        assert_eq!(row0[apos].fg, mode_fg, "active tab fg = mode color");
        assert!(row0[apos].bold, "active tab is bold");
        assert!(
            !row0[apos].underline,
            "active tab is a block, not an underline"
        );
    }

    #[test]
    fn monocle_strip_inactive_tab_has_background_block() {
        // Mirrors the regular strip's inactive-tab block: the `tab_inactive_bg`
        // / `tab_inactive_fg` roles (which default to the historical
        // `Indexed(237)` / overlay2).
        let theme = tt();
        let mut cells: Vec<ViewCell> = (0..2).map(|id| cell_with(id, None)).collect();
        cells[0].title = Some("aa".into());
        cells[1].title = Some("bb".into());
        let view = view_of(cells, monoclev(), 0); // cell 0 focused/active
        let buf = composite(&view, area(80, 24), &theme, "NORMAL", &zj());
        let row0 = &buf[0];
        let bpos = row0.iter().position(|c| c.c == 'b').unwrap();
        assert_eq!(row0[bpos].bg, theme.tab_inactive_bg);
        assert_eq!(row0[bpos].fg, theme.tab_inactive_fg);
        assert!(!row0[bpos].bold, "inactive tab is not bold");
    }

    #[test]
    fn monocle_strip_render_matches_tab_strip_layout() {
        // Hit-testing (`cell_at` via `tab_strip_layout`) must agree with what
        // `build_top_border_content` actually paints. Assert each tab's rendered
        // start column (first cell whose bg is a tab block, i.e. NOT the strip's
        // default-bg leading space / separator) equals the layout's start.
        let theme = tt();
        let mut cells: Vec<ViewCell> = (0..3).map(|id| cell_with(id, None)).collect();
        cells[0].title = Some("alpha".into());
        cells[1].title = Some("bb".into());
        cells[2].title = Some("gamma".into());
        let view = view_of(cells, monoclev(), 1); // middle cell focused
        let a = area(80, 24);
        let buf = composite(&view, a, &theme, "NORMAL", &zj());
        let strip = monocle_strip_rect(&view, a).unwrap();
        let width = strip.width as usize;
        let titles: Vec<String> = view.cells.iter().map(cell_title).collect();
        let segs = tab_strip_layout(&titles, width, &zj(), &tt());
        assert_eq!(segs.len(), 3, "three visible tabs");
        let (_, mode_bg) = theme.mode_colors("NORMAL");
        for TabStripEntry {
            index: idx,
            start,
            end,
        } in segs
        {
            // Every column of the tab carries a tab background block (mode color
            // for the focused tab, Indexed(237) otherwise) rather than the
            // default-bg spaces used for the leading space and " | " separators.
            let expect_bg = if idx == view.focused {
                mode_bg.clone()
            } else {
                theme.tab_inactive_bg.clone()
            };
            for (col, cell) in buf[0].iter().enumerate().take(end).skip(start) {
                assert_eq!(
                    cell.bg, expect_bg,
                    "tab {idx} col {col} bg mismatch (start={start}, end={end})"
                );
            }
            // The column just before `start` is NOT a tab block (leading space or
            // separator), proving `start` is the true left edge.
            if start > 0 {
                assert_ne!(
                    buf[0][start - 1].bg,
                    expect_bg,
                    "column before tab {idx} start must not be part of the block"
                );
            }
        }
    }

    #[test]
    fn cells_area_reserves_status_row() {
        assert_eq!(cells_area(area(80, 24)), area(80, 23));
        // Degenerate heights never underflow.
        assert_eq!(cells_area(area(80, 1)).height, 0);
        assert_eq!(cells_area(area(80, 0)).height, 0);
    }

    #[test]
    fn cell_rects_returns_n_entries() {
        for n in 0..=5 {
            assert_eq!(cell_rects(&view_n(n, gridv(), 0), area(80, 24)).len(), n);
            assert_eq!(cell_rects(&view_n(n, monoclev(), 0), area(80, 24)).len(), n);
        }
    }

    #[test]
    fn cell_rects_within_cells_area() {
        let a = area(80, 24);
        let inner = cells_area(a);
        for n in 1..=5 {
            for r in cell_rects(&view_n(n, gridv(), 0), a).into_iter().flatten() {
                assert!(r.x >= inner.x && r.y >= inner.y);
                assert!(r.x + r.width <= inner.x + inner.width);
                assert!(r.y + r.height <= inner.y + inner.height);
                assert!(r.width > 0 && r.height > 0);
            }
        }
    }

    #[test]
    fn cell_rects_grid_tiles_without_gaps_or_overlap() {
        // With gap 0 the layout engine tiles the cell area exactly. Paint a
        // coverage grid over `cells_area`; every pixel must be covered once.
        let a = area(37, 19); // deliberately not divisible, exercises remainder
        let inner = cells_area(a);
        for n in 1..=5 {
            let mut cover = vec![vec![0u8; inner.width as usize]; inner.height as usize];
            for r in cell_rects(&view_n(n, gridv(), 0), a).into_iter().flatten() {
                for y in r.y..r.y + r.height {
                    for x in r.x..r.x + r.width {
                        cover[y as usize][x as usize] += 1;
                    }
                }
            }
            for (y, row) in cover.iter().enumerate() {
                for (x, &c) in row.iter().enumerate() {
                    assert_eq!(c, 1, "n={n} pixel ({x},{y}) covered {c} times");
                }
            }
        }
    }

    #[test]
    fn monocle_only_focused_has_rect() {
        let a = area(80, 24);
        let v = view_n(4, monoclev(), 2);
        let rects = cell_rects(&v, a);
        assert_eq!(rects.len(), 4);
        // Only the focused cell (index 2) is placed; it fills the cell area
        // BELOW the reserved title strip (top row), never on the strip row.
        let strip = monocle_strip_rect(&v, a).unwrap();
        let below = Rect {
            y: strip.y + strip.height,
            height: cells_area(a).height - strip.height,
            ..cells_area(a)
        };
        assert_eq!(rects[2], Some(below));
        assert!(below.y > strip.y, "focused cell sits below the strip");
        for (i, r) in rects.iter().enumerate() {
            if i != 2 {
                assert!(r.is_none(), "cell {i} should be hidden in monocle");
            }
        }
    }

    #[test]
    fn monocle_strip_rect_reserves_top_row() {
        let mv = view_n(1, monoclev(), 0);
        let gv = view_n(1, gridv(), 0);
        // Monocle: a 1-row strip at the top of the cell area.
        assert_eq!(monocle_strip_rect(&mv, area(80, 24)), Some(area(80, 1)));
        // Non-Monocle layouts have no strip.
        assert_eq!(monocle_strip_rect(&gv, area(80, 24)), None);
        // Height 3: cell area is 2 rows -> strip (1) + a cell row (1).
        assert_eq!(monocle_strip_rect(&mv, area(80, 3)), Some(area(80, 1)));
        // No room (cell area height < 2) -> no strip, so a cell can still show.
        assert_eq!(monocle_strip_rect(&mv, area(80, 2)), None);
        assert_eq!(monocle_strip_rect(&mv, area(80, 1)), None);
        assert_eq!(monocle_strip_rect(&mv, area(80, 0)), None);
        // Zoom and custom_tree both suppress the strip even in Monocle.
        let mut zoomed = view_n(2, monoclev(), 0);
        zoomed.zoom = Some(ZoomMode::Fullscreen);
        assert_eq!(monocle_strip_rect(&zoomed, area(80, 24)), None);
        let mut custom = view_n(2, monoclev(), 0);
        custom.custom_tree = Some(custom.auto_tree());
        assert_eq!(monocle_strip_rect(&custom, area(80, 24)), None);
    }

    #[test]
    fn monocle_strip_lists_every_title_focused_distinct() {
        let mut cells: Vec<ViewCell> = (0..3).map(|id| cell_with(id, None)).collect();
        cells[0].title = Some("alpha / Tab 1".into());
        cells[1].title = Some("beta / Tab 1".into());
        cells[2].title = Some("gamma / Tab 1".into());
        let view = ClientView {
            id: 0,
            name: "v".into(),
            cells,
            layout: monoclev(),
            focused: 1,
            custom_tree: None,
            zoom: None,
            zoom_mode: ZoomMode::Fullscreen,
            float_pct: (90, 90),
        };
        let theme = tt();
        let a = area(80, 24);
        let buf = composite(&view, a, &theme, "NORMAL", &zj());
        // Row 0 is the strip: it lists ALL three titles.
        let row0: String = buf[0].iter().map(|c| c.c).collect();
        assert!(
            row0.contains("alpha / Tab 1"),
            "strip missing alpha: {row0:?}"
        );
        assert!(
            row0.contains("beta / Tab 1"),
            "strip missing beta: {row0:?}"
        );
        assert!(
            row0.contains("gamma / Tab 1"),
            "strip missing gamma: {row0:?}"
        );
        // The strip carries no box-drawing cell corners (it is not a cell).
        assert!(!row0.contains('┌') && !row0.contains('┐'));
        // Shared-function style: the focused entry (beta) is a mode-colored
        // bold block; an unfocused entry (alpha) is on the Indexed(237) inactive
        // background -> visually distinct.
        let (mode_fg, mode_bg) = theme.mode_colors("NORMAL");
        let bpos = row0.find("beta").unwrap();
        let apos = row0.find("alpha").unwrap();
        assert_eq!(buf[0][bpos].fg, mode_fg);
        assert_eq!(buf[0][bpos].bg, mode_bg);
        assert!(buf[0][bpos].bold);
        assert_eq!(buf[0][apos].fg, theme.tab_inactive_fg);
        assert_eq!(buf[0][apos].bg, theme.tab_inactive_bg);
        assert!(!buf[0][apos].bold);
    }

    #[test]
    fn monocle_strip_lists_titles_even_when_focused_waiting() {
        // Focused cell has no snapshot yet (waiting) and an unfocused cell is
        // disconnected: the strip still lists every cell by title, and the
        // focused area shows the waiting placeholder (below the strip).
        let mut waiting = cell_with(0, None); // focused, no snapshot
        waiting.title = Some("alpha / Tab 1".into());
        let mut disconnected = cell_with(1, Some(snap_filled(40, 10, 'B')));
        disconnected.title = Some("beta / Tab 1".into());
        disconnected.disconnected = true;
        let view = ClientView {
            id: 0,
            name: "v".into(),
            cells: vec![waiting, disconnected],
            layout: monoclev(),
            focused: 0,
            custom_tree: None,
            zoom: None,
            zoom_mode: ZoomMode::Fullscreen,
            float_pct: (90, 90),
        };
        let a = area(80, 24);
        let buf = composite(&view, a, &tt(), "NORMAL", &zj());
        let row0: String = buf[0].iter().map(|c| c.c).collect();
        assert!(row0.contains("alpha / Tab 1"));
        assert!(row0.contains("beta / Tab 1"));
        // The focused (waiting) cell's placeholder shows BELOW the strip.
        let below: String = buf[1..]
            .iter()
            .flat_map(|row| row.iter().map(|c| c.c))
            .collect();
        assert!(
            below.contains("waiting"),
            "focused waiting placeholder missing"
        );
    }

    #[test]
    fn monocle_content_below_strip_not_on_it() {
        // The focused snapshot must never land on the strip row (row 0).
        let view = ClientView {
            id: 0,
            name: "v".into(),
            cells: vec![
                cell_with(1, Some(snap_filled(78, 24, 'A'))),
                cell_with(2, Some(snap_filled(78, 24, 'B'))),
            ],
            layout: monoclev(),
            focused: 0,
            custom_tree: None,
            zoom: None,
            zoom_mode: ZoomMode::Fullscreen,
            float_pct: (90, 90),
        };
        let a = area(80, 24);
        let buf = composite(&view, a, &tt(), "NORMAL", &zj());
        // Row 0 is the strip; the focused snapshot char 'A' appears only below.
        assert!(
            !buf[0].iter().any(|c| c.c == 'A'),
            "content leaked onto strip"
        );
        let below_has_a = buf[1..].iter().any(|row| row.iter().any(|c| c.c == 'A'));
        assert!(below_has_a, "focused content missing below the strip");
    }

    #[test]
    fn monocle_strip_click_focuses_that_cell() {
        let mut cells: Vec<ViewCell> = (0..3).map(|id| cell_with(id, None)).collect();
        cells[0].title = Some("alpha / Tab 1".into());
        cells[1].title = Some("beta / Tab 1".into());
        cells[2].title = Some("gamma / Tab 1".into());
        let view = ClientView {
            id: 0,
            name: "v".into(),
            cells,
            layout: monoclev(),
            focused: 0,
            custom_tree: None,
            zoom: None,
            zoom_mode: ZoomMode::Fullscreen,
            float_pct: (90, 90),
        };
        let a = area(80, 24);
        // Locate beta's entry on the strip via the same segment layout used to
        // draw it, then hit-test its middle column.
        let titles: Vec<String> = view.cells.iter().map(cell_title).collect();
        let strip = monocle_strip_rect(&view, a).unwrap();
        let segs = tab_strip_layout(&titles, strip.width as usize, &zj(), &tt());
        let beta = segs.iter().find(|e| e.index == 1).unwrap();
        let mid = strip.x + ((beta.start + beta.end) / 2) as u16;
        assert_eq!(cell_at(&view, a, mid, strip.y, &zj(), &tt()), Some(1));
        // A click below the strip resolves to the focused cell (0).
        assert_eq!(cell_at(&view, a, 5, 5, &zj(), &tt()), Some(0));
    }

    #[test]
    fn capped_monocle_strip_draws_caps_where_cell_at_hits() {
        let theme = CompositorTheme {
            tab_style: crate::config::theme::TabStyle::Rounded,
            ..tt()
        };
        let mut cells: Vec<ViewCell> = (0..3).map(|id| cell_with(id, None)).collect();
        cells[0].title = Some("alpha".into());
        cells[1].title = Some("bb".into());
        cells[2].title = Some("gamma".into());
        let view = view_of(cells, monoclev(), 1);
        let a = area(80, 24);
        let strip = monocle_strip_rect(&view, a).unwrap();
        let titles: Vec<String> = view.cells.iter().map(cell_title).collect();
        for style in [zj(), tmx()] {
            let buf = composite(&view, a, &theme, "NORMAL", &style);
            let row = &buf[(strip.y - a.y) as usize];
            let segs = tab_strip_layout(&titles, strip.width as usize, &style, &theme);
            assert_eq!(segs.len(), 3, "{style:?}");
            for seg in &segs {
                let (l, r) = (strip.x as usize + seg.start, strip.x as usize + seg.end - 1);
                assert_eq!((row[l].c, row[r].c), ('\u{E0B6}', '\u{E0B4}'), "{style:?}");
                assert_eq!(row[l].fg, row[l + 1].bg, "cap takes the chip bg");
                for col in [l, r] {
                    assert_eq!(
                        cell_at(&view, a, col as u16, strip.y, &style, &theme),
                        Some(seg.index),
                        "a click on a cap selects its tab ({style:?})"
                    );
                }
            }
        }
    }

    #[test]
    fn monocle_strip_click_hits_a_lone_cell_from_its_first_column() {
        // THE off-by-one this refactor fixes. A 1-cell Monocle view's strip is
        // drawn by `build_top_border_content`'s single-title branch as a bare
        // ` title ` chip flush at column 0 -- but the client's own copy of the
        // tab-width formula applied the MULTI-tab leading pad unconditionally and
        // reported the chip at 1..len+3. So a click on the chip's first column
        // missed the only cell there was, and the last column resolved to
        // nothing. Both sides now read `tab_strip_layout`.
        let mut cells: Vec<ViewCell> = (0..1).map(|id| cell_with(id, None)).collect();
        cells[0].title = Some("solo / Tab 1".into());
        let view = view_of(cells, monoclev(), 0);
        let a = area(80, 24);
        let strip = monocle_strip_rect(&view, a).unwrap();
        let titles: Vec<String> = view.cells.iter().map(cell_title).collect();
        let segs = tab_strip_layout(&titles, strip.width as usize, &zj(), &tt());
        assert_eq!(segs[0].start, 0, "a lone chip is flush at the strip start");

        // Every column of the painted chip resolves to cell 0 -- including the
        // FIRST, which is what used to miss.
        for rel in segs[0].start..segs[0].end {
            assert_eq!(
                cell_at(&view, a, strip.x + rel as u16, strip.y, &zj(), &tt()),
                Some(0),
                "strip column {rel} did not hit the only cell"
            );
        }

        // And the chip really is painted where the layout says it is.
        let buf = composite(&view, a, &tt(), "NORMAL", &zj());
        let text: String = (segs[0].start..segs[0].end)
            .map(|x| buf[strip.y as usize][strip.x as usize + x].c)
            .collect();
        assert_eq!(text, " solo / Tab 1 ");
    }

    #[test]
    fn monocle_strip_hit_testing_is_char_based_for_wide_titles() {
        // A cell title can be multi-byte (`<host>: pane N` for a remote source),
        // and the strip is laid out in COLUMNS. Measuring in bytes would place
        // every tab after the first far to the right of where it is painted.
        let mut cells: Vec<ViewCell> = (0..2).map(|id| cell_with(id, None)).collect();
        cells[0].title = Some("日本語".into());
        cells[1].title = Some("ab".into());
        let view = view_of(cells, monoclev(), 0);
        let a = area(80, 24);
        let strip = monocle_strip_rect(&view, a).unwrap();
        let titles: Vec<String> = view.cells.iter().map(cell_title).collect();
        let segs = tab_strip_layout(&titles, strip.width as usize, &zj(), &tt());
        // 3 CHARS + 2 padding = 5-wide tabs, not 9 bytes + 2.
        assert_eq!(segs[0].end - segs[0].start, 5);
        for entry in &segs {
            let mid = strip.x + ((entry.start + entry.end) / 2) as u16;
            assert_eq!(
                cell_at(&view, a, mid, strip.y, &zj(), &tt()),
                Some(entry.index),
                "tab {} mid column resolved elsewhere",
                entry.index
            );
        }
    }

    #[test]
    fn monocle_composite_tiny_area_with_cells_no_panic() {
        // Mirrors the empty-view tiny-area guard, but with cells: Monocle must
        // not panic on degenerate heights. Height 2 is the interesting case
        // (strip row 0, focused rect height 1 -> no border).
        let view = ClientView {
            id: 0,
            name: "v".into(),
            cells: vec![
                cell_with(1, Some(snap_filled(10, 3, 'A'))),
                cell_with(2, None),
            ],
            layout: monoclev(),
            focused: 0,
            custom_tree: None,
            zoom: None,
            zoom_mode: ZoomMode::Fullscreen,
            float_pct: (90, 90),
        };
        for (w, h) in [(1u16, 1u16), (5, 1), (10, 2), (10, 3), (0, 0)] {
            let buf = composite(&view, area(w, h), &tt(), "NORMAL", &zj());
            assert_eq!(buf.len(), h as usize);
            assert!(buf.iter().all(|row| row.len() == w as usize));
        }
    }

    #[test]
    fn grid_two_cells_split_left_right() {
        // The n=2 Grid case must remain a left/right split (the PTY harnesses
        // rely on it): cell 0 on the left half, cell 1 on the right half.
        let a = area(120, 40);
        let rects = cell_rects(&view_n(2, gridv(), 0), a);
        let r0 = rects[0].expect("cell 0 placed");
        let r1 = rects[1].expect("cell 1 placed");
        assert_eq!(r0.x, 0);
        assert!(r1.x >= r0.width, "cell 1 must start at/after the split");
        // Both roughly half the width.
        assert!(r0.width >= 58 && r0.width <= 62);
        assert!(r1.width >= 58 && r1.width <= 62);
    }

    #[test]
    fn composite_places_each_snapshot_in_its_cell() {
        // Two side-by-side cells; each snapshot filled with a distinct marker.
        let view = ClientView {
            id: 0,
            name: "v".into(),
            cells: vec![
                cell_with(1, Some(snap_filled(40, 24, 'A'))),
                cell_with(2, Some(snap_filled(40, 24, 'B'))),
            ],
            layout: gridv(),
            focused: 0,
            custom_tree: None,
            zoom: None,
            zoom_mode: ZoomMode::Fullscreen,
            float_pct: (90, 90),
        };
        let a = area(80, 24);
        let buf = composite(&view, a, &tt(), "NORMAL", &zj());
        let rects = cell_rects(&view, a);

        // Interior center of cell 0 must be 'A', cell 1 must be 'B'.
        for (rect, marker) in [(rects[0].unwrap(), 'A'), (rects[1].unwrap(), 'B')] {
            let cx = (rect.x + rect.width / 2) as usize;
            let cy = (rect.y + rect.height / 2) as usize;
            assert_eq!(buf[cy][cx].c, marker, "cell marker mismatch at ({cx},{cy})");
        }
    }

    #[test]
    fn composite_draws_distinct_focused_border() {
        let view = ClientView {
            id: 0,
            name: "v".into(),
            cells: vec![
                cell_with(1, Some(snap_filled(40, 24, 'A'))),
                cell_with(2, Some(snap_filled(40, 24, 'B'))),
            ],
            layout: gridv(),
            focused: 1,
            custom_tree: None,
            zoom: None,
            zoom_mode: ZoomMode::Fullscreen,
            float_pct: (90, 90),
        };
        let a = area(80, 24);
        let theme = tt();
        let buf = composite(&view, a, &theme, "NORMAL", &zj());
        let rects = cell_rects(&view, a);

        // The focused/unfocused distinction is the SAME one the server makes
        // between panes -- `frame_active_fg` vs `frame_fg`, no bold -- because a
        // view cell's border is drawn by the server's own `draw_zellij_border`.
        // (It used to be a hardcoded `Indexed(10)`/`Indexed(8)` + bold pair that
        // matched no theme and never matched a normal tab.)
        let f = rects[1].unwrap();
        let fc = &buf[f.y as usize][f.x as usize];
        assert_eq!(fc.c, '╭');
        assert_eq!(fc.fg, theme.frame_active_fg);
        assert!(!fc.bold);

        // Unfocused cell (index 0) corner is the inactive frame color.
        let u = rects[0].unwrap();
        let uc = &buf[u.y as usize][u.x as usize];
        assert_eq!(uc.c, '╭');
        assert_eq!(uc.fg, theme.frame_fg);
        assert!(!uc.bold);
        assert_ne!(fc.fg, uc.fg);
    }

    #[test]
    fn composite_bottom_anchors_tall_snapshot() {
        // Snapshot taller than the cell interior: first rows carry 'T', last
        // row carries 'L'. Bottom-anchoring must show 'L', never 'T'.
        let cols = 78u16;
        let rows = 100u16;
        let mut cells = vec![
            vec![
                RenderCell {
                    c: 'T',
                    ..RenderCell::default()
                };
                cols as usize
            ];
            rows as usize
        ];
        // Mark the very last row distinctly (latest output) and the very first
        // row (oldest, must scroll off).
        for cell in cells.last_mut().unwrap() {
            cell.c = 'L';
        }
        for cell in cells.first_mut().unwrap() {
            cell.c = 'X';
        }
        let snap = PaneSnapshot {
            cols,
            rows,
            cells,
            cursor_x: 0,
            cursor_y: 0,
            cursor_visible: false,
            application_cursor_keys: false,
            bracketed_paste: false,
            session_visible: false,
        };
        let view = ClientView {
            id: 0,
            name: "v".into(),
            cells: vec![cell_with(1, Some(snap))],
            layout: gridv(),
            focused: 0,
            custom_tree: None,
            zoom: None,
            zoom_mode: ZoomMode::Fullscreen,
            float_pct: (90, 90),
        };
        let a = area(80, 24);
        let buf = composite(&view, a, &tt(), "NORMAL", &zj());

        // The single cell fills the cell area (area minus the status row); its
        // interior bottom row (just above the box border) must be 'L'.
        let inner_bottom = cells_area(a).height as usize - 2;
        assert_eq!(buf[inner_bottom][2].c, 'L');
        // 'X' (the snapshot's very top row) must have scrolled off the top.
        let has_x = buf.iter().any(|row| row.iter().any(|c| c.c == 'X'));
        assert!(
            !has_x,
            "tall snapshot should be bottom-anchored, top row 'X' leaked in"
        );
    }

    #[test]
    fn composite_short_snapshot_top_aligns() {
        // Snapshot shorter than the interior: it should sit at the top of the
        // interior (row iy), not be pushed to the bottom.
        let snap = snap_filled(78, 3, 'S');
        let view = ClientView {
            id: 0,
            name: "v".into(),
            cells: vec![cell_with(1, Some(snap))],
            layout: gridv(),
            focused: 0,
            custom_tree: None,
            zoom: None,
            zoom_mode: ZoomMode::Fullscreen,
            float_pct: (90, 90),
        };
        let a = area(80, 24);
        let buf = composite(&view, a, &tt(), "NORMAL", &zj());
        // Interior starts at row 1 (under the top border).
        assert_eq!(buf[1][2].c, 'S');
    }

    #[test]
    fn composite_empty_snapshot_shows_placeholder() {
        let view = ClientView {
            id: 0,
            name: "v".into(),
            cells: vec![cell_with(42, None)],
            layout: gridv(),
            focused: 0,
            custom_tree: None,
            zoom: None,
            zoom_mode: ZoomMode::Fullscreen,
            float_pct: (90, 90),
        };
        let buf = composite(&view, area(80, 24), &tt(), "NORMAL", &zj());
        // A cell with no snapshot yet shows a `waiting…` placeholder.
        let joined: String = buf.iter().flat_map(|row| row.iter().map(|c| c.c)).collect();
        assert!(joined.contains("waiting"));
    }

    /// The no-snapshot placeholder nests `cell_title` inside `waiting for {}…`,
    /// so the titleless fallback must be an IDENTITY, never a status word --
    /// a `waiting…` fallback rendered the nonsense `waiting for waiting……`.
    #[test]
    fn composite_titleless_cell_never_doubles_the_placeholder() {
        let mut cell = cell_with(7, None);
        cell.conn = ConnId::Remote("mini".into());
        let view = view_of(vec![cell], gridv(), 0);
        let buf = composite(&view, area(80, 24), &tt(), "NORMAL", &zj());
        let joined: String = buf.iter().flat_map(|row| row.iter().map(|c| c.c)).collect();
        assert!(!joined.contains("waiting for waiting"));
        // Both call sites read sensibly: the border label names the cell, and the
        // placeholder names what is being waited for.
        assert!(joined.contains("mini: pane 7"));
        assert!(joined.contains("waiting for mini: pane 7"));
    }

    /// A cell whose source server this terminal cannot reach can never receive a
    /// snapshot, so it must say so instead of waiting forever.
    #[test]
    fn composite_unavailable_cell_shows_reason_not_waiting() {
        let mut cell = cell_with(3, None);
        cell.conn = ConnId::Remote("mini".into());
        cell.unavailable = Some("not connected: mini".to_string());
        let view = view_of(vec![cell], gridv(), 0);
        let buf = composite(&view, area(80, 24), &tt(), "NORMAL", &zj());
        let joined: String = buf.iter().flat_map(|row| row.iter().map(|c| c.c)).collect();
        assert!(joined.contains("not connected: mini"));
        assert!(!joined.contains("waiting"));
    }

    /// `disconnected` (the source dropped) outranks `unavailable` (we never got
    /// there), so a dropped cell keeps its established label.
    #[test]
    fn composite_disconnected_outranks_unavailable() {
        let mut cell = cell_with(4, None);
        cell.disconnected = true;
        cell.unavailable = Some("not connected: mini".to_string());
        let view = view_of(vec![cell], gridv(), 0);
        let buf = composite(&view, area(80, 24), &tt(), "NORMAL", &zj());
        let joined: String = buf.iter().flat_map(|row| row.iter().map(|c| c.c)).collect();
        assert!(joined.contains("disconnected"));
        assert!(!joined.contains("not connected"));
    }

    /// A `ViewList` resync must carry `unavailable` forward, or the cell would
    /// snap back to `waiting…` on every broadcast.
    #[test]
    fn from_info_carries_unavailable_forward() {
        let mut prev_cell = cell_with(5, None);
        prev_cell.conn = ConnId::Remote("mini".into());
        prev_cell.unavailable = Some("not connected: mini".to_string());
        let prev = view_of(vec![prev_cell], gridv(), 0);
        let info = ViewInfo {
            id: prev.id,
            name: prev.name.clone(),
            cells: vec![crate::protocol::CellInfo {
                id: 5,
                conn: ConnDescriptor::Remote("mini".into()),
                pane_id: 5,
                pending: None,
                origin: None,
            }],
            layout: gridv(),
            custom_tree: None,
            focused: 0,
            zoomed: false,
            zoom_mode: ZoomMode::Fullscreen,
            float_pct: (90, 90),
        };
        let rebuilt = ClientView::from_info(&info, Some(&prev));
        assert_eq!(
            rebuilt.cells[0].unavailable.as_deref(),
            Some("not connected: mini")
        );
    }

    /// A cell whose source pane the server reported gone says `pane closed`, and
    /// the last snapshot it happens to hold is NOT painted -- presenting frozen
    /// content as live is the lie this state exists to prevent.
    #[test]
    fn composite_exited_cell_shows_pane_closed_not_stale_content() {
        let mut cell = cell_with(6, Some(snap_filled(40, 20, 'A')));
        cell.exited = true;
        let view = view_of(vec![cell], gridv(), 0);
        let buf = composite(&view, area(80, 24), &tt(), "NORMAL", &zj());
        let joined: String = buf.iter().flat_map(|row| row.iter().map(|c| c.c)).collect();
        assert!(joined.contains("pane closed"));
        assert!(!joined.contains("waiting"));
        assert!(!joined.contains('A'));
    }

    /// `exited` is a fact the server reported; `disconnected`/`unavailable` are
    /// inferences about reachability. The fact wins.
    #[test]
    fn composite_exited_outranks_disconnected_and_unavailable() {
        let mut cell = cell_with(7, None);
        cell.exited = true;
        cell.disconnected = true;
        cell.unavailable = Some("not connected: mini".to_string());
        let view = view_of(vec![cell], gridv(), 0);
        let buf = composite(&view, area(80, 24), &tt(), "NORMAL", &zj());
        let joined: String = buf.iter().flat_map(|row| row.iter().map(|c| c.c)).collect();
        assert!(joined.contains("pane closed"));
        assert!(!joined.contains("disconnected"));
        assert!(!joined.contains("not connected"));
    }

    /// An exited cell has no source grid, so it offers no content geometry and
    /// shows no cursor even while focused -- a cursor there would invite typing
    /// into a pane that no longer exists.
    #[test]
    fn exited_cell_has_no_content_geometry_or_cursor() {
        let mut cell = cell_with(8, Some(snap_filled(40, 20, 'A')));
        cell.exited = true;
        let view = view_of(vec![cell], gridv(), 0);
        assert!(cell_content_geometry(&view, area(80, 24), 0, &zj()).is_none());
        assert!(focused_cursor(&view, area(80, 24), &zj()).is_none());
    }

    #[test]
    fn a_pending_cell_shows_its_reason_and_maps_no_content() {
        let mut cell = cell_with(3, Some(snap_filled(10, 4, 'S')));
        cell.pending = Some(CellPending::Dormant);
        assert_eq!(
            pending_label(&cell).as_deref(),
            Some("session not restored")
        );
        cell.conn = ConnId::Remote("mini".into());
        cell.pending = Some(CellPending::Unverified);
        assert_eq!(
            pending_label(&cell).as_deref(),
            Some("checking mini: pane 3…")
        );
        cell.unavailable = Some("build mismatch: mini".into());
        assert_eq!(
            pending_label(&cell).as_deref(),
            Some("build mismatch: mini")
        );
        let view = view_of(vec![cell], gridv(), 0);
        let area = Rect {
            x: 0,
            y: 0,
            width: 40,
            height: 12,
        };
        assert!(cell_content_geometry(&view, area, 0, &BorderStyle::ZellijStyle).is_none());
    }

    #[test]
    fn from_info_takes_pending_from_the_server_never_from_prev() {
        let mut prev_cell = cell_with(9, None);
        prev_cell.pending = Some(CellPending::Dormant);
        let prev = view_of(vec![prev_cell], gridv(), 0);
        let info = ViewInfo {
            id: prev.id,
            name: prev.name.clone(),
            cells: vec![crate::protocol::CellInfo {
                id: 9,
                conn: ConnDescriptor::Local,
                pane_id: 9,
                pending: None,
                origin: None,
            }],
            layout: gridv(),
            custom_tree: None,
            focused: 0,
            zoomed: false,
            zoom_mode: ZoomMode::Fullscreen,
            float_pct: (90, 90),
        };
        assert_eq!(
            ClientView::from_info(&info, Some(&prev)).cells[0].pending,
            None
        );
    }

    /// A `ViewList` resync must carry `exited` forward. Without it the cell would
    /// reset on every broadcast, be re-subscribed, and flicker between
    /// `waiting…` and `pane closed` as the server re-reported the death.
    #[test]
    fn from_info_carries_exited_forward() {
        let mut prev_cell = cell_with(9, None);
        prev_cell.exited = true;
        let prev = view_of(vec![prev_cell], gridv(), 0);
        let info = ViewInfo {
            id: prev.id,
            name: prev.name.clone(),
            cells: vec![crate::protocol::CellInfo {
                id: 9,
                conn: ConnDescriptor::Local,
                pane_id: 9,
                pending: None,
                origin: None,
            }],
            layout: gridv(),
            custom_tree: None,
            focused: 0,
            zoomed: false,
            zoom_mode: ZoomMode::Fullscreen,
            float_pct: (90, 90),
        };
        let rebuilt = ClientView::from_info(&info, Some(&prev));
        assert!(rebuilt.cells[0].exited);
    }

    #[test]
    fn composite_disconnected_cell_shows_label() {
        let mut cell = cell_with(1, Some(snap_filled(40, 20, 'A')));
        cell.disconnected = true;
        let view = ClientView {
            id: 0,
            name: "v".into(),
            cells: vec![cell],
            layout: gridv(),
            focused: 0,
            custom_tree: None,
            zoom: None,
            zoom_mode: ZoomMode::Fullscreen,
            float_pct: (90, 90),
        };
        let buf = composite(&view, area(80, 24), &tt(), "NORMAL", &zj());
        let joined: String = buf.iter().flat_map(|row| row.iter().map(|c| c.c)).collect();
        assert!(joined.contains("disconnected"));
        // The stale snapshot content must NOT bleed through.
        assert!(!joined.contains('A'));
    }

    #[test]
    fn monocle_draws_only_focused_cell() {
        let view = ClientView {
            id: 0,
            name: "v".into(),
            cells: vec![
                cell_with(1, Some(snap_filled(78, 24, 'A'))),
                cell_with(2, Some(snap_filled(78, 24, 'B'))),
            ],
            layout: monoclev(),
            focused: 1,
            custom_tree: None,
            zoom: None,
            zoom_mode: ZoomMode::Fullscreen,
            float_pct: (90, 90),
        };
        let buf = composite(&view, area(80, 24), &tt(), "NORMAL", &zj());
        let joined: String = buf.iter().flat_map(|row| row.iter().map(|c| c.c)).collect();
        assert!(joined.contains('B'));
        assert!(
            !joined.contains('A'),
            "monocle must hide the unfocused cell"
        );
    }

    #[test]
    fn cell_at_hit_tests_grid() {
        // 2 cells side-by-side across an 80-wide area: left half -> 0, right -> 1.
        let view = ClientView {
            id: 0,
            name: "v".into(),
            cells: vec![cell_with(1, None), cell_with(2, None)],
            layout: gridv(),
            focused: 0,
            custom_tree: None,
            zoom: None,
            zoom_mode: ZoomMode::Fullscreen,
            float_pct: (90, 90),
        };
        let a = area(80, 24);
        let rects = cell_rects(&view, a);
        // A point inside each rect resolves to that index.
        for (i, r) in rects.iter().enumerate() {
            let r = r.unwrap();
            let x = r.x + r.width / 2;
            let y = r.y + r.height / 2;
            assert_eq!(cell_at(&view, a, x, y, &zj(), &tt()), Some(i));
        }
        // A click on the reserved status row hits nothing.
        assert_eq!(cell_at(&view, a, 10, a.height - 1, &zj(), &tt()), None);
        // Empty view: no hit.
        let empty = ClientView::new("e".into());
        assert_eq!(cell_at(&empty, a, 10, 10, &zj(), &tt()), None);
    }

    #[test]
    fn cell_at_monocle_keeps_focus() {
        let view = ClientView {
            id: 0,
            name: "v".into(),
            cells: vec![cell_with(1, None), cell_with(2, None)],
            layout: monoclev(),
            focused: 1,
            custom_tree: None,
            zoom: None,
            zoom_mode: ZoomMode::Fullscreen,
            float_pct: (90, 90),
        };
        assert_eq!(cell_at(&view, area(80, 24), 5, 5, &zj(), &tt()), Some(1));
    }

    #[test]
    fn focused_cursor_only_when_visible_and_focused() {
        let mut snap = snap_filled(40, 10, 'A');
        snap.cursor_visible = true;
        snap.cursor_x = 3;
        snap.cursor_y = 9; // last row of the snapshot
        let view = ClientView {
            id: 0,
            name: "v".into(),
            cells: vec![cell_with(1, Some(snap.clone())), cell_with(2, Some(snap))],
            layout: gridv(),
            focused: 0,
            custom_tree: None,
            zoom: None,
            zoom_mode: ZoomMode::Fullscreen,
            float_pct: (90, 90),
        };
        let a = area(80, 24);
        // Focused cell 0: interior origin (ix=1, iy=1); snapshot (10 rows) fits in
        // the interior so start=0 -> cursor row = iy + 9, col = ix + 3.
        let rects = cell_rects(&view, a);
        let f = rects[0].unwrap();
        let got = focused_cursor(&view, a, &zj()).expect("cursor shown");
        assert_eq!(got, (f.x + 1 + 3, f.y + 1 + 9));

        // A hidden source cursor -> no cursor.
        let mut hidden = snap_filled(40, 10, 'A');
        hidden.cursor_visible = false;
        let view2 = ClientView {
            id: 0,
            name: "v".into(),
            cells: vec![cell_with(1, Some(hidden))],
            layout: gridv(),
            focused: 0,
            custom_tree: None,
            zoom: None,
            zoom_mode: ZoomMode::Fullscreen,
            float_pct: (90, 90),
        };
        assert_eq!(focused_cursor(&view2, a, &zj()), None);

        // A disconnected focused cell -> no cursor.
        let mut cell = cell_with(1, Some(snap_filled(40, 10, 'A')));
        if let Some(s) = cell.snapshot.as_mut() {
            s.cursor_visible = true;
        }
        cell.disconnected = true;
        let view3 = ClientView {
            id: 0,
            name: "v".into(),
            cells: vec![cell],
            layout: gridv(),
            focused: 0,
            custom_tree: None,
            zoom: None,
            zoom_mode: ZoomMode::Fullscreen,
            float_pct: (90, 90),
        };
        assert_eq!(focused_cursor(&view3, a, &zj()), None);
    }

    #[test]
    fn layout_next_cycles_through_all_automatic_modes() {
        // From the last automatic mode, next() walks every automatic mode and
        // never yields Custom.
        let names: Vec<String> = {
            let mut m = LayoutMode::Rows(RowsLayout);
            let mut out = Vec::new();
            for _ in 0..8 {
                m = m.next();
                out.push(m.name().to_string());
            }
            out
        };
        assert_eq!(
            names,
            vec![
                "bsp",
                "master",
                "master_left",
                "master_right",
                "monocle",
                "grid",
                "columns",
                "rows"
            ]
        );
    }

    #[test]
    fn move_focus_grid_navigation() {
        // Geometry-driven: 4 cells in a grid. Neighbor relations come from the
        // real cell rects, not index arithmetic. Assertions below are validated
        // against the actual `cell_rects` geometry (see the guard block).
        let a = area(80, 24);
        let cells = cells_area(a);
        let mk = || ClientView {
            id: 0,
            name: "v".into(),
            cells: (1..=4).map(|id| cell_with(id, None)).collect(),
            layout: gridv(),
            focused: 0,
            custom_tree: None,
            zoom: None,
            zoom_mode: ZoomMode::Fullscreen,
            float_pct: (90, 90),
        };
        // Sanity: confirm the grid lays 4 cells as a 2x2 (two rows of two), so
        // the neighbor expectations below are the geometric truth.
        let rects: Vec<Rect> = cell_rects(&mk(), a).into_iter().flatten().collect();
        assert_eq!(rects.len(), 4);
        let xs: std::collections::BTreeSet<u16> = rects.iter().map(|r| r.x).collect();
        let ys: std::collections::BTreeSet<u16> = rects.iter().map(|r| r.y).collect();
        assert_eq!(xs.len(), 2, "two distinct columns: {rects:?}");
        assert_eq!(ys.len(), 2, "two distinct rows: {rects:?}");

        let mut view = mk();
        // From top-left: right -> top-right neighbor.
        assert!(view.move_focus(FocusDirection::Right, cells));
        let after_right = view.focused;
        assert_ne!(after_right, 0, "right moved off the top-left cell");
        // Down from there -> the cell below it.
        assert!(view.move_focus(FocusDirection::Down, cells));
        let after_down = view.focused;
        assert_ne!(after_down, after_right, "down moved to another row");
        // Left -> back to the left column (bottom-left).
        assert!(view.move_focus(FocusDirection::Left, cells));
        let after_left = view.focused;
        assert_ne!(after_left, after_down, "left moved off the right column");
        // Up -> back to the top-left where we started.
        assert!(view.move_focus(FocusDirection::Up, cells));
        assert_eq!(view.focused, 0, "up returns to the top-left cell");
        // At an edge: no movement, returns false.
        assert!(!view.move_focus(FocusDirection::Left, cells));
        assert_eq!(view.focused, 0);
        assert!(!view.move_focus(FocusDirection::Up, cells));
        assert_eq!(view.focused, 0);
    }

    #[test]
    fn move_focus_grid_geometry_after_restructure() {
        // The bug fix: two side-by-side cells A|B; move B down so A is on top and
        // B on the bottom; focus-up from B must land on A (index-based grid math
        // used to make this a no-op). Drive it through a `custom_tree` that
        // encodes the restructured A-top/B-bottom split.
        use crate::server::layout::{Direction, LayoutNode};
        let a = area(80, 24);
        let cells = cells_area(a);
        // Build the A(top)/B(bottom) tree over cell ids 1 (A) and 2 (B).
        let tree = LayoutNode::Split {
            direction: Direction::Horizontal,
            ratio: 0.5,
            first: Box::new(LayoutNode::new_stack(1)),
            second: Box::new(LayoutNode::new_stack(2)),
        };
        let mut view = ClientView {
            id: 0,
            name: "v".into(),
            cells: (1..=2).map(|id| cell_with(id, None)).collect(),
            layout: gridv(),
            focused: 1, // B (bottom) focused
            custom_tree: Some(tree),
            zoom: None,
            zoom_mode: ZoomMode::Fullscreen,
            float_pct: (90, 90),
        };
        // Focus UP from the bottom cell must reach the TOP cell (index 0 = A).
        assert!(
            view.move_focus(FocusDirection::Up, cells),
            "focus-up after a down-move must move"
        );
        assert_eq!(
            view.focused, 0,
            "focus-up from bottom lands on the top cell"
        );
        // And back down returns to B.
        assert!(view.move_focus(FocusDirection::Down, cells));
        assert_eq!(view.focused, 1);
    }

    #[test]
    fn move_focus_monocle_pages_through_cells() {
        let cells = cells_area(area(80, 24));
        let mut view = ClientView {
            id: 0,
            name: "v".into(),
            cells: (1..=3).map(|id| cell_with(id, None)).collect(),
            layout: monoclev(),
            focused: 0,
            custom_tree: None,
            zoom: None,
            zoom_mode: ZoomMode::Fullscreen,
            float_pct: (90, 90),
        };
        assert!(view.move_focus(FocusDirection::Right, cells));
        assert_eq!(view.focused, 1);
        assert!(view.move_focus(FocusDirection::Right, cells));
        assert_eq!(view.focused, 2);
        assert!(!view.move_focus(FocusDirection::Right, cells)); // at the end
        assert!(view.move_focus(FocusDirection::Left, cells));
        assert_eq!(view.focused, 1);
    }

    #[test]
    fn move_focus_empty_is_noop() {
        let cells = cells_area(area(80, 24));
        let mut view = ClientView::new("v".into());
        assert!(!view.move_focus(FocusDirection::Right, cells));
        assert_eq!(view.focused, 0);
    }

    #[test]
    fn clamp_focus_after_removal() {
        let mut view = ClientView {
            id: 0,
            name: "v".into(),
            cells: (1..=3).map(|id| cell_with(id, None)).collect(),
            layout: gridv(),
            focused: 2,
            custom_tree: None,
            zoom: None,
            zoom_mode: ZoomMode::Fullscreen,
            float_pct: (90, 90),
        };
        view.cells.pop();
        view.clamp_focus();
        assert_eq!(view.focused, 1);
        view.cells.clear();
        view.clamp_focus();
        assert_eq!(view.focused, 0);
    }

    #[test]
    fn composite_empty_view_shows_hint_full_size() {
        // A view with zero cells (e.g. a freshly-created `w n` view) must
        // composite to a full-size buffer without panicking, and show a centered
        // "Add panes to this view" hint. The full-size invariant lets an overlay
        // (session manager, view picker) render on top of an empty view:
        // `paint_view` blits this buffer, then lays the overlay over it. Both
        // Grid and Monocle must hold.
        for layout in [gridv(), monoclev()] {
            let view = ClientView {
                id: 0,
                name: "empty".into(),
                cells: vec![],
                layout,
                focused: 0,
                custom_tree: None,
                zoom: None,
                zoom_mode: ZoomMode::Fullscreen,
                float_pct: (90, 90),
            };
            let a = area(80, 24);
            let buf = composite(&view, a, &tt(), "NORMAL", &zj());
            assert_eq!(buf.len(), a.height as usize, "row count");
            assert!(
                buf.iter().all(|row| row.len() == a.width as usize),
                "col count"
            );
            let joined: String = buf.iter().flat_map(|row| row.iter().map(|c| c.c)).collect();
            assert!(
                joined.contains("Add panes to this view"),
                "empty-view hint missing"
            );
        }
    }

    #[test]
    fn composite_empty_view_hint_clamps_on_tiny_area() {
        // On an area too small for the full label it must not panic and must
        // stay within bounds (clamped).
        let view = ClientView::new("empty".into());
        for (w, h) in [(1u16, 1u16), (5, 1), (10, 3), (0, 0)] {
            let buf = composite(&view, area(w, h), &tt(), "NORMAL", &zj());
            assert_eq!(buf.len(), h as usize);
            assert!(buf.iter().all(|row| row.len() == w as usize));
        }
    }

    #[test]
    fn status_bar_shows_name_and_layout() {
        let a = area(80, 24);
        let mut buf = vec![vec![RenderCell::default(); a.width as usize]; a.height as usize];
        let theme = CompositorTheme::default();
        draw_status_bar(
            &mut buf,
            a,
            "NORMAL",
            "MyView",
            Some("alpha / Tab 1"),
            "grid",
            None,
            &theme,
        );
        let bar: String = buf[a.height as usize - 1].iter().map(|c| c.c).collect();
        assert!(bar.contains("[NORMAL]"), "mode missing: {bar:?}");
        assert!(bar.contains("MyView"), "view name missing: {bar:?}");
        assert!(bar.contains("alpha / Tab 1"), "title missing: {bar:?}");
        assert!(bar.contains("grid"), "layout name missing: {bar:?}");
    }

    #[test]
    fn status_bar_handles_no_title() {
        // An empty view (no focused cell title) must not panic.
        let a = area(40, 10);
        let mut buf = vec![vec![RenderCell::default(); a.width as usize]; a.height as usize];
        let theme = CompositorTheme::default();
        draw_status_bar(&mut buf, a, "NORMAL", "Empty", None, "grid", None, &theme);
        let bar: String = buf[a.height as usize - 1].iter().map(|c| c.c).collect();
        assert!(bar.contains("Empty"));
        assert!(bar.contains("grid"));
    }

    fn bar_text(row: &[RenderCell]) -> String {
        row.iter().map(|c| c.c).collect()
    }

    #[test]
    fn a_notice_sits_between_the_mode_and_the_layout_name() {
        let theme = CompositorTheme::default();
        let row = status_bar_row(
            "NORMAL",
            "MyView",
            Some("alpha / Tab 1"),
            "grid",
            Some("go to tab: pane closed"),
            80,
            &theme,
        );
        let bar = bar_text(&row);
        let mode = bar.find("[NORMAL]").expect("mode");
        let notice = bar.find("go to tab: pane closed").expect("notice");
        let layout = bar.rfind("grid").expect("layout");
        assert!(mode < notice && notice < layout, "{bar:?}");
        assert!(
            !bar.contains("MyView"),
            "the notice replaces the name: {bar:?}"
        );
        assert!(!bar.contains("alpha / Tab 1"), "and the title: {bar:?}");
        let at = bar[..notice].chars().count();
        assert!(row[at].bold, "the notice is bold");
        assert_eq!(row[at].bg, theme.status_bar_bg);
    }

    #[test]
    fn a_long_notice_is_cut_and_never_overwrites_the_mode() {
        let theme = CompositorTheme::default();
        let long = "go to tab: ".to_string() + &"x".repeat(200);
        let row = status_bar_row("NORMAL", "V", None, "grid", Some(&long), 40, &theme);
        let bar = bar_text(&row);
        assert!(bar.starts_with(" [NORMAL] "), "{bar:?}");
        assert!(bar.contains('\u{2026}'), "cut with an ellipsis: {bar:?}");
        assert!(bar.trim_end().ends_with("grid"), "{bar:?}");
        assert_eq!(row.len(), 40);
    }

    #[test]
    fn a_narrow_bar_drops_the_layout_name_for_the_notice() {
        let theme = CompositorTheme::default();
        // " [NORMAL] " is 10 columns and " grid " 6, so 22 columns leave the
        // notice 5 beside the layout name: fewer than NOTICE_MIN_COLS.
        let row = status_bar_row(
            "NORMAL",
            "V",
            None,
            "grid",
            Some("go to tab: busy"),
            22,
            &theme,
        );
        let bar = bar_text(&row);
        assert!(!bar.contains("grid"), "{bar:?}");
        assert!(bar.contains(" go to tab"), "{bar:?}");
        assert!(bar.ends_with('\u{2026}'), "{bar:?}");
    }

    #[test]
    fn no_notice_draws_the_bar_as_before() {
        let theme = CompositorTheme::default();
        let row = status_bar_row(
            "NORMAL",
            "MyView",
            Some("alpha / Tab 1"),
            "grid",
            None,
            80,
            &theme,
        );
        let bar = bar_text(&row);
        assert!(
            bar.contains("MyView") && bar.contains("alpha / Tab 1"),
            "{bar:?}"
        );
        assert!(bar.trim_end().ends_with("grid"), "{bar:?}");
        assert!(
            row[" [NORMAL] ".len()..].iter().all(|c| !c.bold),
            "nothing past the mode label is bold without a notice"
        );
    }

    // -- Border-style parity with a normal tab -------------------------------

    /// Give every stack in `node` the same display names a view gives its
    /// titleless local cells (`cell_title`'s `pane <id>` fallback), so a server
    /// pane's top-border label is directly comparable to a view cell's.
    fn name_stacks(node: &mut LayoutNode) {
        match node {
            LayoutNode::Stack { panes, names, .. } => {
                *names = panes.iter().map(|id| format!("pane {id}")).collect();
            }
            LayoutNode::Split { first, second, .. } => {
                name_stacks(first);
                name_stacks(second);
            }
        }
    }

    /// Composite the same cell arrangement as a NORMAL TAB via the server
    /// compositor: same tree, same content area (`cells_area`, i.e. one row
    /// reserved for the status bar), same focused pane, same theme.
    fn server_frame(view: &ClientView, a: Rect, style: &BorderStyle) -> Vec<Vec<RenderCell>> {
        use crate::screen::Screen;
        use crate::server::compositor::StatusInfo;
        use crate::server::session::TabActivity;
        let mut tree = view_tree(view).into_owned();
        name_stacks(&mut tree);
        let inner = cells_area(a);
        let screens: Vec<(PaneId, Screen)> = view
            .cells
            .iter()
            .map(|c| (c.id, Screen::new(a.width, inner.height, 100)))
            .collect();
        let mut pane_screens: std::collections::HashMap<PaneId, &Screen> =
            std::collections::HashMap::new();
        for (id, s) in &screens {
            pane_screens.insert(*id, s);
        }
        let status = StatusInfo {
            mode: "NORMAL".to_string(),
            session_name: "s".to_string(),
            tabs: vec![("Tab 1".to_string(), true, TabActivity::None)],
            layout_mode: "grid".to_string(),
            search_info: None,
        };
        let (buf, _) = crate::server::compositor::composite(
            &tree,
            &pane_screens,
            inner,
            style,
            crate::config::StackStyle::Tabs,
            &status,
            a.width,
            a.height,
            0,
            view.focused_id(),
            None,
            &std::collections::HashMap::new(),
            &tt(),
        );
        buf
    }

    /// The decisive parity check for bug 1: composite the same three-cell Grid
    /// arrangement BOTH as a view (client compositor) and as a normal tab (server
    /// compositor), then assert every border cell agrees on glyph, colors and
    /// bold. It fails the moment either side grows its own box-drawing code.
    #[test]
    fn view_cell_frame_matches_server_pane_frame_zellij() {
        let a = area(80, 24);
        let view = view_n(3, gridv(), 1);
        let vbuf = composite(&view, a, &tt(), "NORMAL", &zj());
        let sbuf = server_frame(&view, a, &BorderStyle::ZellijStyle);

        let mut checked = 0usize;
        for rect in cell_rects(&view, a).into_iter().flatten() {
            let (x0, y0) = (rect.x as usize, rect.y as usize);
            let (x1, y1) = (x0 + rect.width as usize - 1, y0 + rect.height as usize - 1);
            for y in y0..=y1 {
                for x in x0..=x1 {
                    // Perimeter only: the interior holds content, not frame.
                    if y != y0 && y != y1 && x != x0 && x != x1 {
                        continue;
                    }
                    let v = &vbuf[y][x];
                    let s = &sbuf[y][x];
                    assert_eq!(
                        (v.c, &v.fg, &v.bg, v.bold),
                        (s.c, &s.fg, &s.bg, s.bold),
                        "border mismatch at ({x},{y})"
                    );
                    checked += 1;
                }
            }
        }
        assert!(checked > 100, "too few border cells compared: {checked}");

        // And no square corner survives anywhere in the view.
        let all: String = vbuf.iter().flatten().map(|c| c.c).collect();
        assert!(all.contains('╭') && all.contains('╮'));
        assert!(all.contains('╰') && all.contains('╯'));
        for sq in ['┌', '┐', '└', '┘'] {
            assert!(!all.contains(sq), "square corner {sq} still drawn");
        }
    }

    /// Tmux style: the view draws no box at all and puts the SAME dividers the
    /// server puts between tmux panes, in the same places and colors.
    #[test]
    fn view_cells_match_server_panes_tmux() {
        let a = area(80, 24);
        let view = view_n(3, gridv(), 1);
        let vbuf = composite(&view, a, &tt(), "NORMAL", &tmx());
        let sbuf = server_frame(&view, a, &BorderStyle::TmuxStyle);

        let mut dividers = 0usize;
        for (y, srow) in sbuf.iter().enumerate().take(a.height as usize - 1) {
            for (x, s) in srow.iter().enumerate() {
                if s.c == '\u{2502}' || s.c == '\u{2500}' {
                    let v = &vbuf[y][x];
                    assert_eq!((v.c, &v.fg), (s.c, &s.fg), "divider mismatch at ({x},{y})");
                    dividers += 1;
                }
            }
        }
        assert!(dividers > 20, "too few dividers compared: {dividers}");

        // No box border, no rounded corners, no per-cell title in tmux style.
        let all: String = vbuf.iter().flatten().map(|c| c.c).collect();
        for ch in ['╭', '╮', '╰', '╯'] {
            assert!(!all.contains(ch), "tmux style drew a box corner {ch}");
        }
    }

    /// Toggling the style must actually change what a view paints (bug 2: the
    /// view rendered identically in both styles because it ignored the style).
    #[test]
    fn toggling_style_changes_what_a_view_paints() {
        let a = area(80, 24);
        let view = view_n(2, gridv(), 0);
        let z: Vec<char> = composite(&view, a, &tt(), "NORMAL", &zj())
            .iter()
            .flatten()
            .map(|c| c.c)
            .collect();
        let t: Vec<char> = composite(&view, a, &tt(), "NORMAL", &tmx())
            .iter()
            .flatten()
            .map(|c| c.c)
            .collect();
        assert_ne!(z, t);
    }

    /// The subscription size is the region actually painted, per style.
    #[test]
    fn the_content_rect_tracks_the_border_style() {
        let v = view_n(1, gridv(), 0);
        let size = |rect, style: &BorderStyle| {
            let c = cell_content_rect(&v, 0, rect, style);
            (c.width, c.height)
        };
        let r = Rect {
            x: 0,
            y: 0,
            width: 40,
            height: 12,
        };
        assert_eq!(size(r, &zj()), (38, 10));
        assert_eq!(size(r, &tmx()), (40, 12));
        // Below the shared border threshold zellij also goes edge-to-edge.
        let tiny = Rect {
            width: 2,
            height: 2,
            ..r
        };
        assert_eq!(size(tiny, &zj()), (2, 2));
    }

    /// The tmux Monocle strip is the server's tab bar (status-bar background),
    /// and hit-testing follows it: flush left, with no zellij leading space.
    #[test]
    fn monocle_strip_tmux_uses_tab_bar_and_flush_hit_testing() {
        let a = area(80, 24);
        let view = view_n(3, monoclev(), 1);
        let theme = tt();
        let buf = composite(&view, a, &theme, "NORMAL", &tmx());
        let strip = monocle_strip_rect(&view, a).expect("strip");
        let row = &buf[strip.y as usize];
        let last = strip.width as usize - 1;
        // The tmux tab bar fills the whole row with the status-bar background;
        // the zellij top-border strip writes only its tab cells and leaves the
        // rest of the row on the default background.
        assert_eq!(row[last].bg, theme.status_bar_bg);
        let zrow = &composite(&view, a, &theme, "NORMAL", &zj())[strip.y as usize];
        assert_eq!(zrow[last].bg, CellColor::Default);
        let text: String = row.iter().map(|c| c.c).collect();
        assert!(text.contains("pane 1"), "titles missing: {text:?}");

        let titles: Vec<String> = view.cells.iter().map(cell_title).collect();
        let zsegs = tab_strip_layout(&titles, strip.width as usize, &zj(), &tt());
        let tsegs = tab_strip_layout(&titles, strip.width as usize, &tmx(), &tt());
        assert_eq!(
            zsegs[0].start, 1,
            "zellij strip starts after a leading space"
        );
        assert_eq!(tsegs[0].start, 0, "tmux tab bar starts flush left");
        // A click on the first tab still resolves to cell 0 in tmux style.
        assert_eq!(cell_at(&view, a, strip.x, strip.y, &tmx(), &tt()), Some(0));
    }

    // -- Stacks ---------------------------------------------------------------

    /// Four cells, the second and third in one stack with the second shown and
    /// focused: `[1] [2*, 3] [4]`.
    fn stacked() -> ClientView {
        let mut v = view_n(4, columnsv(), 1);
        let mut tree = LayoutNode::new_stack(1);
        tree.split_vertical(1, 4);
        tree.split_vertical(1, 2);
        tree.add_to_stack(2, 3);
        tree.activate(2);
        v.custom_tree = Some(tree);
        v
    }

    fn both_styles() -> [BorderStyle; 2] {
        [zj(), tmx()]
    }

    #[test]
    fn a_stack_shows_one_cell_and_its_bar_names_them_all() {
        let a = area(160, 30);
        let v = stacked();
        for style in both_styles() {
            assert!(cell_rects(&v, a)[2].is_none(), "the other member is hidden");
            let bars = stack_bars(&v, a, &style);
            assert_eq!(bars.len(), 1, "{style:?}");
            assert_eq!((&bars[0].members, bars[0].active), (&vec![1, 2], 0));
            let row: String = composite(&v, a, &tt(), "NORMAL", &style)[0]
                .iter()
                .map(|c| c.c)
                .collect();
            let strip = bars[0].strip;
            let bar: String = row
                .chars()
                .skip(strip.x as usize)
                .take(strip.width as usize)
                .collect();
            assert!(bar.contains("pane 2") && bar.contains("pane 3"), "{bar:?}");
            assert!(
                !bar.contains("pane 1") && !bar.contains("pane 4"),
                "{bar:?}"
            );
        }
    }

    /// Every column of a bar resolves to the cell `tab_strip_layout` put there.
    #[test]
    fn a_bars_labels_are_hit_where_they_are_drawn() {
        let a = area(160, 30);
        let v = stacked();
        for style in both_styles() {
            let bar = stack_bars(&v, a, &style).remove(0);
            let titles: Vec<String> = [1, 2].iter().map(|&i| cell_title(&v.cells[i])).collect();
            let entries = tab_strip_layout(&titles, bar.strip.width as usize, &style, &tt());
            assert_eq!(entries.len(), 2);
            for col in 0..bar.strip.width {
                let want = entries
                    .iter()
                    .find(|e| (e.start..e.end).contains(&(col as usize)))
                    .map(|e| bar.members[e.index]);
                let at = |y| stack_label_at(&v, a, bar.strip.x + col, y, &style, &tt());
                assert_eq!(at(bar.strip.y), want, "{style:?} column {col}");
                assert_eq!(at(bar.strip.y + 1), None);
                let clicked = cell_at(&v, a, bar.strip.x + col, bar.strip.y, &style, &tt());
                assert_eq!(clicked, want.or(Some(1)), "{style:?} column {col}");
            }
        }
    }

    /// The whole frame above the status bar, not only the bar, is what a tab
    /// with the same tree draws.
    #[test]
    fn a_stacked_cell_looks_like_a_tabs_stack() {
        let a = area(160, 30);
        let mut v = stacked();
        for c in &mut v.cells {
            c.snapshot = Some(snap_filled(0, 0, ' '));
        }
        for style in both_styles() {
            for focused in [1, 0] {
                v.focused = focused;
                let vbuf = composite(&v, a, &tt(), "NORMAL", &style);
                let sbuf = server_frame(&v, a, &style);
                for y in 0..a.height as usize - 1 {
                    for x in 0..a.width as usize {
                        let (c, s) = (&vbuf[y][x], &sbuf[y][x]);
                        assert_eq!(
                            (c.c, &c.fg, &c.bg, c.bold),
                            (s.c, &s.fg, &s.bg, s.bold),
                            "{style:?} focused {focused} at ({x},{y})"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn a_tmux_stack_loses_one_content_row_to_its_bar_everywhere() {
        let a = area(160, 30);
        let mut v = stacked();
        let rect = cell_rects(&v, a)[1].unwrap();
        let content = cell_content_rect(&v, 1, rect, &tmx());
        assert_eq!(
            content,
            Rect {
                y: rect.y + 1,
                height: rect.height - 1,
                ..rect
            }
        );
        let alone = cell_rects(&v, a)[0].unwrap();
        assert_eq!(cell_content_rect(&v, 0, alone, &tmx()), alone);
        assert_eq!(
            cell_content_rect(&v, 1, rect, &zj()).height,
            rect.height - 2,
            "a zellij bar is in the frame's top line"
        );

        let mut snap = snap_filled(content.width, content.height, 'x');
        snap.cursor_visible = true;
        v.cells[1].snapshot = Some(snap);
        assert_eq!(focused_cursor(&v, a, &tmx()), Some((content.x, content.y)));
        assert_eq!(
            cell_content_at(&v, a, content.x, content.y, &tmx()),
            Some((1, 0, 0))
        );
        assert_eq!(cell_content_at(&v, a, rect.x, rect.y, &tmx()), None);
        assert_eq!(
            cell_menu_anchor(&v, a, 1, &tmx()),
            Some((content.x, content.y))
        );
    }

    #[test]
    fn a_fullscreen_zoom_covers_the_bars_and_a_float_leaves_them() {
        let a = area(160, 30);
        let mut v = stacked();
        for style in both_styles() {
            let bar = stack_bars(&v, a, &style);
            v.zoom = Some(ZoomMode::Fullscreen);
            assert!(stack_bars(&v, a, &style).is_empty());
            let rect = cell_rects(&v, a)[1].unwrap();
            let single = view_n(1, gridv(), 0);
            assert_eq!(
                cell_content_rect(&v, 1, rect, &style),
                cell_content_rect(&single, 0, rect, &style),
                "no row is kept for a bar that is not drawn"
            );
            v.zoom = Some(ZoomMode::Float);
            assert_eq!(stack_bars(&v, a, &style), bar);
            v.float_pct = (100, 100);
            let strip = bar[0].strip;
            assert_eq!(
                stack_label_at(&v, a, strip.x + 2, strip.y, &style, &tt()),
                None,
                "a box over the bar takes the click"
            );
            v.float_pct = (90, 90);
            v.zoom = None;
        }
    }

    #[test]
    fn an_automatic_view_and_a_slot_too_small_have_no_bar() {
        let a = area(160, 30);
        for style in both_styles() {
            assert!(stack_bars(&view_n(4, columnsv(), 0), a, &style).is_empty());
            assert!(stack_bars(&view_n(4, monoclev(), 0), a, &style).is_empty());
            assert!(stack_bars(&stacked(), area(160, 2), &style).is_empty());
        }
    }

    #[test]
    fn a_hand_arrangement_made_from_monocle_moves_focus_by_position() {
        let a = area(160, 30);
        let inner = cells_area(a);
        let mut v = stacked();
        v.layout = monoclev();
        v.focused = 0;
        assert!(
            !v.move_focus(FocusDirection::Down, inner),
            "paging would go to the next cell"
        );
        assert!(v.move_focus(FocusDirection::Right, inner));
        assert_eq!(v.focused, 1);
        assert!(v.move_focus(FocusDirection::Right, inner));
        assert_eq!(v.focused, 2, "along the stack first, as in a tab");
        v.custom_tree.as_mut().unwrap().activate(3);
        assert!(v.move_focus(FocusDirection::Right, inner));
        assert_eq!(v.focused, 3, "then out of it");
        assert!(v.move_focus(FocusDirection::Left, inner));
        assert_eq!(v.focused, 2, "back to the member that is shown");
    }

    /// The message as it goes out, which can be compared.
    fn wire(msg: ClientMessage) -> String {
        serde_json::to_string(&msg).unwrap()
    }

    fn sent(v: &ClientView, cmd: RemuxCommand) -> Result<String, String> {
        stack_command(v, area(160, 30), &cmd, Some("Ctrl-a w a"))
            .expect("a stack command")
            .map(wire)
    }

    #[test]
    fn stack_next_and_previous_wrap_in_the_focused_stack() {
        let mut v = stacked();
        let focus = |cell_id| Ok(wire(ClientMessage::ViewSetFocus { id: 0, cell_id }));
        assert_eq!(sent(&v, RemuxCommand::PaneStackNext), focus(3));
        assert_eq!(sent(&v, RemuxCommand::PaneStackPrev), focus(3));
        v.focused = 2;
        v.custom_tree.as_mut().unwrap().activate(3);
        assert_eq!(sent(&v, RemuxCommand::PaneStackNext), focus(2));
        v.focused = 0;
        let refusal = Err("stack: this cell is not in a stack".to_string());
        assert_eq!(sent(&v, RemuxCommand::PaneStackNext), refusal);

        let m = view_n(3, monoclev(), 2);
        assert_eq!(sent(&m, RemuxCommand::PaneStackNext), focus(1));
        assert_eq!(sent(&m, RemuxCommand::PaneStackPrev), focus(2));
        let one = view_n(1, monoclev(), 0);
        assert_eq!(sent(&one, RemuxCommand::PaneStackNext), refusal);
    }

    #[test]
    fn a_stack_command_names_the_cell_beside_or_says_why_not() {
        let v = view_n(2, columnsv(), 0);
        assert_eq!(
            sent(&v, RemuxCommand::PaneStackIntoRight),
            Ok(wire(ClientMessage::ViewStackCell {
                id: 0,
                cell_id: 1,
                target: 2
            }))
        );
        let mut zoomed = view_n(2, columnsv(), 0);
        zoomed.zoom = Some(ZoomMode::Fullscreen);
        assert_eq!(
            sent(&zoomed, RemuxCommand::PaneStackIntoRight),
            sent(&v, RemuxCommand::PaneStackIntoRight),
            "the neighbour is the one in the arrangement under the zoom"
        );
        for (cmd, side) in [
            (RemuxCommand::PaneStackIntoLeft, "to the left"),
            (RemuxCommand::PaneStackIntoUp, "above"),
            (RemuxCommand::PaneStackIntoDown, "below"),
        ] {
            assert_eq!(sent(&v, cmd), Err(format!("stack: no cell {side}")));
        }
        let last = view_n(2, columnsv(), 1);
        assert_eq!(
            sent(&last, RemuxCommand::PaneStackIntoRight),
            Err("stack: no cell to the right".into())
        );
        assert_eq!(
            sent(&v, RemuxCommand::PaneUnstackLeft),
            Err("unstack: this cell is not in a stack".into())
        );
        assert_eq!(
            sent(&stacked(), RemuxCommand::PaneUnstackDown),
            Ok(wire(ClientMessage::ViewUnstackCell {
                id: 0,
                cell_id: 2,
                dir: FocusDirection::Down
            }))
        );
        assert_eq!(
            sent(&v, RemuxCommand::PaneStackAdd),
            Err("stack add: a view shows existing panes, add one with Ctrl-a w a".into())
        );
        let unbound = stack_command(&v, area(160, 30), &RemuxCommand::PaneStackAdd, None)
            .map(|r| r.map(wire));
        assert_eq!(
            unbound,
            Some(Err("stack add: a view shows existing panes".into()))
        );
        let empty = view_n(0, columnsv(), 0);
        for cmd in [
            RemuxCommand::PaneStackIntoLeft,
            RemuxCommand::PaneUnstackUp,
            RemuxCommand::PaneStackNext,
            RemuxCommand::PaneStackAdd,
        ] {
            let got = sent(&empty, cmd);
            assert_eq!(got, Err("stack: this view has no cells".into()));
        }
        assert!(stack_command(&v, area(160, 30), &RemuxCommand::PaneClose, None).is_none());
    }

    #[test]
    fn only_a_hidden_cell_whose_pane_is_shown_is_a_hidden_alias() {
        let a = area(160, 30);
        let mut v = stacked();
        let aliases = |v: &ClientView| -> Vec<bool> {
            let rects = cell_rects(v, a);
            (0..4).map(|i| v.is_hidden_alias(&rects, i)).collect()
        };
        assert_eq!(aliases(&v), [false; 4]);
        v.cells[2].pane_id = v.cells[1].pane_id;
        assert_eq!(aliases(&v), [false, false, true, false]);
        v.cells[2].conn = ConnId::Remote("mini".into());
        assert_eq!(aliases(&v), [false; 4], "the same id on another server");
    }

    // -- Border drag ----------------------------------------------------------

    fn columnsv() -> LayoutMode {
        LayoutMode::Columns(crate::server::layout::ColumnsLayout)
    }

    fn with_snapshots(mut v: ClientView, a: Rect, style: &BorderStyle) -> ClientView {
        let rects = cell_rects(&v, a);
        for (i, rect) in rects.into_iter().enumerate() {
            let Some(rect) = rect else { continue };
            let c = cell_content_rect(&v, i, rect, style);
            v.cells[i].snapshot = Some(snap_filled(c.width, c.height, 'x'));
        }
        v
    }

    #[test]
    fn a_border_press_hits_the_band_and_misses_either_side() {
        let a = area(100, 31);
        let v = view_n(2, columnsv(), 0);
        for (style, hits, misses) in [
            (tmx(), vec![49], vec![48, 50]),
            (zj(), vec![49, 50], vec![48, 51]),
        ] {
            for x in hits {
                let s =
                    view_split_at(&v, a, &style, x, 10).unwrap_or_else(|| panic!("{style:?} {x}"));
                assert_eq!(
                    (s.path.as_slice(), &s.direction),
                    (&[][..], &Direction::Vertical)
                );
            }
            for x in misses {
                assert!(
                    view_split_at(&v, a, &style, x, 10).is_none(),
                    "{style:?} {x}"
                );
            }
        }
        let v = view_n(2, LayoutMode::Rows(RowsLayout), 0);
        for (style, hits, misses) in [
            (tmx(), vec![14], vec![13, 15]),
            (zj(), vec![14, 15], vec![13, 16]),
        ] {
            for y in hits {
                let s =
                    view_split_at(&v, a, &style, 40, y).unwrap_or_else(|| panic!("{style:?} {y}"));
                assert_eq!(s.direction, Direction::Horizontal);
            }
            for y in misses {
                assert!(
                    view_split_at(&v, a, &style, 40, y).is_none(),
                    "{style:?} {y}"
                );
            }
        }
    }

    #[test]
    fn no_border_drag_under_a_zoom_in_monocle_or_with_one_cell() {
        let a = area(100, 31);
        let mut full = view_n(2, columnsv(), 0);
        full.zoom = Some(ZoomMode::Fullscreen);
        let float = floated(2, columnsv(), 0);
        let mono = view_n(2, monoclev(), 0);
        let one = view_n(1, columnsv(), 0);
        for v in [&full, &float, &mono, &one] {
            assert!(view_splits(v, a).is_empty(), "{:?} {:?}", v.layout, v.zoom);
            for x in 0..a.width {
                for y in 0..a.height {
                    assert!(view_split_at(v, a, &zj(), x, y).is_none());
                    assert!(view_split_at(v, a, &tmx(), x, y).is_none());
                }
            }
        }
    }

    #[test]
    fn a_zellij_band_never_takes_a_content_cell() {
        let a = area(90, 31);
        let style = zj();
        for layout in [gridv(), columnsv(), LayoutMode::Rows(RowsLayout)] {
            let v = with_snapshots(view_n(5, layout, 0), a, &style);
            let mut band = 0;
            for x in 0..a.width {
                for y in 0..a.height {
                    if view_split_at(&v, a, &style, x, y).is_some() {
                        band += 1;
                        assert!(cell_content_at(&v, a, x, y, &style).is_none(), "({x}, {y})");
                        assert!(cell_at(&v, a, x, y, &style, &tt()).is_some(), "({x}, {y})");
                    }
                }
            }
            assert!(band > 0);
        }
    }

    /// A tmux divider is drawn over the content's last column or row, as in a
    /// tab, so there the band is exactly the cells the divider is drawn on.
    #[test]
    fn a_tmux_band_is_exactly_the_drawn_divider() {
        let a = area(90, 31);
        for layout in [gridv(), columnsv(), LayoutMode::Rows(RowsLayout)] {
            let v = view_n(5, layout, 0);
            let rects: Vec<(PaneId, Rect)> = cell_rects(&v, a)
                .into_iter()
                .zip(&v.cells)
                .map(|(r, c)| (c.id, r.unwrap()))
                .collect();
            let blank = vec![vec![RenderCell::default(); a.width as usize]; a.height as usize];
            let mut drawn = blank.clone();
            draw_tmux_dividers(&mut drawn, &rects, &tt());
            for x in 0..a.width {
                for y in 0..a.height {
                    let divider = drawn[y as usize][x as usize] != blank[y as usize][x as usize];
                    let band = view_split_at(&v, a, &tmx(), x, y).is_some();
                    assert_eq!(band, divider, "({x}, {y})");
                }
            }
        }
    }

    #[test]
    fn the_splits_children_are_the_cells_rects() {
        let a = area(90, 31);
        for layout in [gridv(), columnsv(), LayoutMode::Rows(RowsLayout)] {
            let v = view_n(5, layout, 2);
            let splits = view_splits(&v, a);
            let rects: Vec<Rect> = cell_rects(&v, a).into_iter().flatten().collect();
            let areas: Vec<Rect> = splits.iter().map(|s| s.area).collect();
            let mut children = Vec::new();
            for s in &splits {
                for child in [s.first, s.second] {
                    assert!(
                        rects.contains(&child) || areas.contains(&child),
                        "{child:?} is neither a cell nor a split"
                    );
                    children.push(child);
                }
            }
            for r in &rects {
                assert!(children.contains(r), "{r:?} is no split's child");
            }
        }
    }

    #[test]
    fn a_split_is_found_again_by_path_only_with_its_direction() {
        let a = area(90, 31);
        let v = view_n(3, columnsv(), 0);
        let s = view_split_at(&v, a, &tmx(), 29, 5).unwrap();
        assert_eq!(
            view_split_by_path(&v, a, &s.path, &s.direction),
            Some(s.clone())
        );
        assert_eq!(
            view_split_by_path(&v, a, &s.path, &Direction::Horizontal),
            None
        );
        assert_eq!(
            view_split_by_path(&v, a, &[true, true, true], &s.direction),
            None
        );
        let grab = layout::grab_offset(&s, 29, 5);
        let r = view_split_ratio(&s, grab, 36, 5);
        assert!((r * f32::from(s.area.width) - f32::from(s.first.width + 7)).abs() < 1e-3);
    }

    #[test]
    fn a_splits_sides_name_the_cells_under_it() {
        let mut v = view_n(3, columnsv(), 0);
        assert_eq!(view_split_sides(&v, &[]), Some((vec![1], vec![2, 3])));
        assert_eq!(view_split_sides(&v, &[true]), Some((vec![2], vec![3])));
        assert_eq!(view_split_sides(&v, &[false]), None);
        v.cells.remove(0);
        assert_eq!(view_split_sides(&v, &[]), Some((vec![2], vec![3])));
    }
}
