//! Session model for Remux terminal multiplexer.
//!
//! This module manages the bookkeeping for sessions, folders, and tabs.
//! It is pure -- no PTY management, no I/O -- just state management.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};

use super::layout::{
    self, find_neighbor, relocate_pane_to_edge, swap_panes, CustomLayout, Direction,
    EnabledLayouts, FocusDirection, GridLayout, LayoutMode, LayoutNode, MasterLayout, PaneId, Rect,
    StackShift,
};
use crate::config::{BorderStyle, StackStyle, ZoomMode};
use crate::protocol::{
    CellId, CellPending, ConnDescriptor, FolderTreeEntry, PaneTreeEntry, SessionTreeEntry,
    TabTreeEntry, ViewId,
};

/// Unique identifier for a session (its name).
pub type SessionId = String;

/// Unique identifier for a folder (its name).
pub type FolderId = String;

/// Unique identifier for a tab.
pub type TabId = u64;

/// Summary information about a session, returned by listing operations.
#[derive(Debug, Clone)]
pub struct SessionInfo {
    pub name: String,
    pub folder: Option<String>,
    pub tab_count: usize,
    pub pane_count: usize,
}

/// Summary information about a folder, returned by listing operations.
#[derive(Debug, Clone)]
pub struct FolderInfo {
    pub name: String,
    pub session_count: usize,
}

/// Top-level server state containing all sessions and folders.
#[derive(Debug, Serialize, Deserialize)]
pub struct ServerState {
    pub folders: HashMap<FolderId, Folder>,
    pub sessions: HashMap<SessionId, Session>,
    next_pane_id: u64,
    next_tab_id: u64,
    /// The server-owned shared-view registry, persisted with the sessions. A
    /// restore keeps it verbatim; the daemon then prunes the cells whose pane
    /// did not come back. `#[serde(default)]` because a file written before
    /// views were persisted has no such key.
    #[serde(default)]
    pub views: Vec<ServerView>,
    /// Monotonic source for [`ViewId`]s. Guarded to stay 1-based, because a
    /// file without the key deserializes it as 0.
    #[serde(default)]
    next_view_id: ViewId,
    /// A random id for this server's saved state, sent in every
    /// `SessionTree`. A client records it on each remote cell it adds to a
    /// view, and a restored cell whose remote now reports another id is gone:
    /// a remote that lost its state reissues pane ids from 1, so the same id
    /// would name an unrelated pane. Generated at startup when none was loaded.
    #[serde(default)]
    pub state_id: Option<String>,
}

/// One cell of a [`ServerView`]: a reference to a real pane on a specific
/// connection (from the client's perspective). The server stores the descriptor
/// verbatim and never resolves it — resolution is the client's job.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerViewCell {
    /// Stable, per-view identity, also used as the pseudo-[`PaneId`] in the
    /// view's layout tree (so add/remove never invalidates a `custom_tree`).
    pub id: CellId,
    pub conn: ConnDescriptor,
    pub pane_id: PaneId,
    /// Why the cell cannot be streamed yet. Set by a restore and never saved,
    /// so a clone through serde (`PersistedState::from_server`) drops it and
    /// every restore sets it again.
    #[serde(skip)]
    pub pending: Option<CellPending>,
    /// The `state_id` the adding client last saw from this cell's remote.
    /// `None` for a Local cell, and for one added by a client that sent none.
    #[serde(default)]
    pub origin: Option<String>,
}

/// A shared, server-owned View: a virtual tab whose cells alias real panes on
/// any connection. Mirrors the client-side `ClientView` model (same layout
/// engine, same stable-id cell keys, same custom-tree semantics) but lives on
/// the server so every connected client sees one consistent arrangement.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerView {
    pub id: ViewId,
    pub name: String,
    pub cells: Vec<ServerViewCell>,
    /// Automatic layout mode; defaults to Grid on create (matching the client).
    pub layout: LayoutMode,
    /// Persistent manual arrangement keyed by [`ServerViewCell::id`]; `Some`
    /// once a cell has been resized/moved. While `Some`, `layout_name()` reads
    /// `custom`. `ViewCycleLayout` resets it to `None`.
    pub custom_tree: Option<LayoutNode>,
    /// Index into `cells` of the focused cell.
    pub focused: usize,
    /// How the focused cell is zoomed, `None` when it is not. A zoom always
    /// names the focused cell, so this one field is what a tab's `zoomed_pane`
    /// and `zoom_mode` are together.
    pub zoom: Option<ZoomMode>,
    /// Monotonic source for this view's [`CellId`]s.
    next_cell_id: CellId,
}

impl ServerView {
    /// A fresh empty view with no cells.
    fn new(id: ViewId, name: String, layout: LayoutMode) -> Self {
        ServerView {
            id,
            name,
            cells: Vec::new(),
            layout,
            custom_tree: None,
            focused: 0,
            zoom: None,
            next_cell_id: 1,
        }
    }

    /// The layout name shown to clients: `custom` while a `custom_tree` is
    /// active, else the automatic mode's name. Mirrors `ClientView::layout_name`.
    pub fn layout_name(&self) -> &str {
        if self.custom_tree.is_some() {
            "custom"
        } else {
            self.layout.name()
        }
    }

    /// Switch to the automatic layout `mode`. A view keeps no saved manual
    /// arrangement, so the custom tree is dropped rather than remembered. A
    /// float ends, as it does in a tab, and a fullscreen zoom stays.
    ///
    /// The master carries over only from a master layout on screen. A
    /// hand-arranged view keeps its old `layout` under `custom_tree`, so that
    /// field alone would carry a master that a hand-arranged tab, whose layout
    /// is Custom, does not keep.
    fn set_layout(&mut self, mode: LayoutMode) {
        self.layout = if self.custom_tree.is_none() {
            mode.keeping_master_of(&self.layout)
        } else {
            mode
        };
        self.custom_tree = None;
        self.release_float_zoom();
    }

    /// Whether the cells are stacked one at a time. A hand-arranged view keeps
    /// its `layout` as Monocle under a `custom_tree`, which tiles the cells.
    fn is_monocle(&self) -> bool {
        matches!(self.layout, LayoutMode::Monocle(_)) && self.custom_tree.is_none()
    }

    /// End a float zoom, leaving a fullscreen zoom alone. Returns whether one
    /// was released.
    fn release_float_zoom(&mut self) -> bool {
        let floated = self.zoom == Some(ZoomMode::Float);
        if floated {
            self.zoom = None;
        }
        floated
    }

    /// The stable id of the focused cell, or `0` when the view is empty.
    fn focused_id(&self) -> CellId {
        self.cells.get(self.focused).map(|c| c.id).unwrap_or(0)
    }

    /// The array index of the cell with stable `id`, if present.
    fn index_of_id(&self, id: CellId) -> Option<usize> {
        self.cells.iter().position(|c| c.id == id)
    }

    /// Build the automatic layout tree over the current cells (keyed by stable
    /// id, focused cell active). Mirrors `ClientView::auto_tree`.
    fn auto_tree(&self) -> LayoutNode {
        let ids: Vec<PaneId> = self.cells.iter().map(|c| c.id).collect();
        self.layout.build_tree(&ids, self.focused_id())
    }

    /// Make the focused cell the shown member of its stack. Every mutator that
    /// moves focus or changes the tree ends with this, because keys go to the
    /// focused cell and would otherwise reach a pane nobody can see. In
    /// automatic Monocle there is no stored tree: `auto_tree` shows the focused
    /// cell by construction.
    fn show_focused(&mut self) {
        let id = self.focused_id();
        if let Some(tree) = self.custom_tree.as_mut() {
            tree.activate(id);
        }
    }

    /// Apply `change` to the arrangement of the focused cell `cell_id`, then
    /// release any zoom. `change` reports whether it did anything. When it did
    /// not, the view is left as it was, still automatic if it was, and
    /// `Err(refusal)` is returned.
    ///
    /// A client names the cell that was focused when the key was pressed. A
    /// request for any other cell is refused, because another terminal moved
    /// focus in between: the neighbour was picked for a cell that is no longer
    /// there, and acting would also take focus back from that terminal.
    fn rearrange(
        &mut self,
        cell_id: CellId,
        refusal: &'static str,
        change: impl FnOnce(&mut LayoutNode) -> bool,
    ) -> Result<(), &'static str> {
        if self.index_of_id(cell_id).ok_or("no such cell")? != self.focused {
            return Err("not the focused cell");
        }
        let mut tree = self.custom_tree.clone().unwrap_or_else(|| self.auto_tree());
        if !change(&mut tree) {
            return Err(refusal);
        }
        self.custom_tree = Some(tree);
        self.zoom = None;
        self.show_focused();
        Ok(())
    }

    fn unstack_cell(&mut self, cell_id: CellId, dir: FocusDirection) -> Result<(), &'static str> {
        self.rearrange(cell_id, "not in a stack", |tree| {
            layout::unstack_pane(tree, cell_id, dir)
        })
    }

    /// Remove cell `cell_id`, pruning it from any custom tree. Focus stays on
    /// the cell it was on. If that cell went, focus goes to the next member of
    /// the stack it shared, as in a tab, or else is clamped. A zoom names the
    /// focused cell, so removing a lower cell without this would move the zoom
    /// to another pane. Returns whether the cell existed.
    fn remove_cell(&mut self, cell_id: CellId) -> bool {
        let Some(idx) = self.index_of_id(cell_id) else {
            return false;
        };
        if idx == self.focused {
            self.release_float_zoom();
        }
        self.cells.remove(idx);
        let mut stack_mate = None;
        if let Some(tree) = self.custom_tree.as_mut() {
            let shared = layout::stack_of(tree, cell_id).is_some_and(|(len, _)| len > 1);
            match tree.close_pane(cell_id) {
                Some(next) if shared && idx == self.focused => stack_mate = Some(next),
                Some(_) => {}
                None => self.custom_tree = None,
            }
        }
        if idx < self.focused {
            self.focused -= 1;
        }
        self.clamp_focus();
        if let Some(mate) = stack_mate.and_then(|id| self.index_of_id(id)) {
            self.focused = mate;
        }
        self.show_focused();
        true
    }

    /// Clamp `focused` into range after the cell list changed.
    fn clamp_focus(&mut self) {
        if self.cells.is_empty() {
            self.focused = 0;
        } else if self.focused >= self.cells.len() {
            self.focused = self.cells.len() - 1;
        }
    }
}

/// A fresh [`ServerState::state_id`]: 32 hex characters from `/dev/urandom`,
/// or from the clock and the pid where that cannot be read.
pub fn new_state_id() -> String {
    use std::io::Read;
    let mut bytes = [0u8; 16];
    let read = std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut bytes));
    if read.is_err() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let mixed = nanos ^ (u128::from(std::process::id()) << 64);
        bytes = mixed.to_le_bytes();
    }
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// What [`ServerState::prune_restored_views`] changed, for the log.
#[derive(Debug, Default, PartialEq)]
pub struct ViewPruneReport {
    /// Views in the registry before the prune.
    pub views: usize,
    /// Cells in the registry before the prune.
    pub cells: usize,
    pub dropped_cells: usize,
    /// Kept cells marked [`CellPending::Dormant`].
    pub dormant_cells: usize,
    /// Remote cells marked [`CellPending::Unverified`].
    pub unverified_cells: usize,
    /// `(view, cells kept, cells before)` for each view that lost a cell and
    /// still has one.
    pub pruned_views: Vec<(ViewId, usize, usize)>,
    /// Views deleted because no cell was left.
    pub dropped_views: Vec<ViewId>,
}

impl ViewPruneReport {
    pub fn changed(&self) -> bool {
        self.dropped_cells > 0 || !self.dropped_views.is_empty()
    }
}

/// What [`ServerState::view_apply_verdict`] changed.
#[derive(Debug, Default, PartialEq)]
pub struct VerdictOutcome {
    pub live: usize,
    pub dormant: usize,
    pub gone: usize,
    /// The view lost its last cell and was deleted.
    pub view_dropped: bool,
}

impl VerdictOutcome {
    pub fn changed(&self) -> bool {
        self.live + self.dormant + self.gone > 0
    }
}

/// A folder groups related sessions together.
#[derive(Debug, Serialize, Deserialize)]
pub struct Folder {
    pub name: String,
    pub session_ids: Vec<SessionId>,
}

/// A session contains one or more tabs.
#[derive(Debug, Serialize, Deserialize)]
pub struct Session {
    pub name: String,
    pub folder: Option<FolderId>,
    pub tabs: Vec<Tab>,
    pub active_tab: usize,
    /// Border rendering style for this session. Initialized from
    /// `config.appearance.border_style` and toggled at runtime.
    #[serde(default = "default_border_style")]
    pub border_style: BorderStyle,
    /// Tracks an in-progress pane rename: (pane_id, original_name).
    /// Present only while a client is actively typing a new name.
    #[serde(skip)]
    pub rename_state: Option<(PaneId, String)>,
}

impl Session {
    /// The pane a client's input (keys, mouse, scroll) should reach: the active
    /// tab's [`Tab::input_target`]. The active tab is session-wide, so every
    /// attached client agrees on it.
    pub fn input_target(&self) -> Option<PaneId> {
        self.tabs.get(self.active_tab).map(Tab::input_target)
    }

    /// The active tab's popup pane while it is visible. This is the one
    /// "does the popup own input" test the daemon's guards share.
    pub fn visible_popup(&self) -> Option<PaneId> {
        self.tabs.get(self.active_tab).and_then(Tab::visible_popup)
    }

    /// Keep `active_tab` on the same tab after the tab at `removed` left
    /// `tabs`, or clamp it to the last tab when the active tab was the one
    /// removed and was last.
    fn after_tab_removed(&mut self, removed: usize) {
        if self.active_tab >= self.tabs.len() {
            self.active_tab = self.tabs.len().saturating_sub(1);
        } else if self.active_tab > removed {
            self.active_tab -= 1;
        }
        // Removing the active tab moves focus to a different existing tab that
        // may carry stale background activity; clear it (harmless no-op when
        // the surviving active tab was already clean).
        if let Some(tab) = self.tabs.get_mut(self.active_tab) {
            tab.activity = TabActivity::None;
            tab.last_output = None;
        }
    }
}

/// Per-tab activity state for background activity monitoring (tmux-like
/// `monitor-activity` / `monitor-silence`).
///
/// Only ever applies to *background* tabs (a tab that is not its session's
/// `active_tab`); the foreground tab is always [`TabActivity::None`] because it
/// is being viewed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum TabActivity {
    /// No pending activity (default / cleared on focus).
    #[default]
    None,
    /// The tab produced new output while in the background ("needs attention").
    Activity,
    /// The tab emitted a terminal bell (BEL). Takes precedence over `Activity`
    /// until the tab is focused.
    Bell,
    /// The tab was active but has since gone quiet ("finished").
    Silent,
}

/// A tab holds a layout tree and tracks the focused pane.
#[derive(Debug, Serialize, Deserialize)]
pub struct Tab {
    pub id: TabId,
    pub name: String,
    pub layout: LayoutNode,
    pub focused_pane: PaneId,
    #[serde(default)]
    pub layout_mode: LayoutMode,
    #[serde(default)]
    pub pane_order: Vec<PaneId>,
    #[serde(default)]
    pub zoomed_pane: Option<PaneId>,
    /// How `zoomed_pane` is shown. Only meaningful while `zoomed_pane` is
    /// set, and always rewritten when a zoom is taken, so a stale value left by
    /// a release is never read.
    #[serde(default)]
    pub zoom_mode: ZoomMode,
    /// The user's last manually-arranged (`Custom`) layout tree, snapshotted
    /// when the automatic-layout cycle moves away from it so the cycle can
    /// return to it later. `None` until the user has a custom arrangement.
    #[serde(default)]
    pub saved_custom_layout: Option<LayoutNode>,
    /// Runtime-only background activity state. Not persisted: activity is a
    /// live-session concern, meaningless once a session is dormant/restored.
    #[serde(skip)]
    pub activity: TabActivity,
    /// Runtime-only timestamp of the most recent background output, used to
    /// promote `Activity` to `Silent` after a quiet threshold. Not persisted.
    #[serde(skip)]
    pub last_output: Option<Instant>,
    /// This tab's popup-terminal pane, spawned lazily on the tab's first
    /// `PopupToggle` and kept until its shell exits or the tab closes.
    ///
    /// A real PTY pane in the daemon's pane map, but deliberately **NOT** a
    /// member of any tab's `pane_order` or layout tree -- it floats above the
    /// layout instead of taking space in it. A field on the tab rather than a
    /// session-level map, so moving, renaming and removing a tab carry the popup
    /// with no cleanup path. Runtime-only: PTYs don't survive a server restart
    /// (a restored session re-spawns its shells), so persisting this would
    /// resurrect an empty box.
    #[serde(skip)]
    pub popup_pane: Option<PaneId>,
    /// Whether this tab's popup is drawn over the layout. Per tab, so leaving a
    /// tab with its popup open and coming back finds it open. Runtime-only for
    /// the same reason as `popup_pane`.
    #[serde(skip)]
    pub popup_visible: bool,
}

impl Tab {
    fn with_pane(id: TabId, name: &str, pane: PaneId, layout_mode: LayoutMode) -> Self {
        Tab {
            id,
            name: name.to_string(),
            layout: LayoutNode::new_stack(pane),
            focused_pane: pane,
            layout_mode,
            pane_order: vec![pane],
            zoomed_pane: None,
            zoom_mode: ZoomMode::Fullscreen,
            saved_custom_layout: None,
            activity: TabActivity::None,
            last_output: None,
            popup_pane: None,
            popup_visible: false,
        }
    }

    /// The pane this tab's input (keys, mouse, scroll) should reach.
    ///
    /// **The popup input chokepoint.** While the popup is visible it owns input,
    /// but `focused_pane` is deliberately left untouched so hiding the popup
    /// returns input to exactly the pane that had it before.
    pub fn input_target(&self) -> PaneId {
        self.visible_popup().unwrap_or(self.focused_pane)
    }

    /// The popup pane while it is visible, else `None`.
    pub fn visible_popup(&self) -> Option<PaneId> {
        if self.popup_visible {
            self.popup_pane
        } else {
            None
        }
    }

    /// Clear the popup, returning its pane id so the caller can kill the PTY.
    pub fn take_popup(&mut self) -> Option<PaneId> {
        self.popup_visible = false;
        self.popup_pane.take()
    }

    /// Take `pane` out of the layout tree and `pane_order` without touching
    /// its PTY. Returns the pane the tree shows in its place, or `None` when
    /// the tab is now empty. The caller decides where focus goes.
    ///
    /// Detaching the zoomed pane un-zooms the tab, as tmux does:
    /// `zoomed_pane` names the pane painted full-area, so a detached id there
    /// would paint a pane the tab no longer owns.
    pub fn detach_pane(&mut self, pane: PaneId) -> Option<PaneId> {
        let survivor = self.layout.close_pane(pane);
        self.pane_order.retain(|&id| id != pane);
        if self.zoomed_pane == Some(pane) {
            self.zoomed_pane = None;
        }
        survivor
    }

    /// Rebuild an automatic layout from `pane_order` around the focused pane.
    /// A `Custom` tree is the user's own arrangement and is left as it is.
    pub fn rebuild_if_automatic(&mut self) {
        if self.layout_mode.is_automatic() {
            let tree = self
                .layout_mode
                .build_tree(&self.pane_order, self.focused_pane);
            self.replace_layout(tree);
        }
    }

    /// Swap the focused pane with `neighbor`. Focus stays on the moved pane.
    ///
    /// Under an automatic layout the swap is made in `pane_order` and the
    /// layout stays automatic. When the shown tree is not what the automatic
    /// layout builds from `pane_order`, a rebuild would revert more than the
    /// swap, so the swap is made in the tree and the tab ejects to Custom.
    pub fn swap_focused_with(&mut self, neighbor: PaneId, area: Rect) {
        let focused = self.focused_pane;
        if let Some(swap) = layout::swap_in_build_order(
            &self.layout_mode,
            &self.pane_order,
            focused,
            &self.layout,
            area,
            focused,
            neighbor,
        ) {
            self.pane_order.swap(swap.i, swap.j);
            self.layout_mode = swap.mode;
            self.replace_layout(swap.tree);
        } else if swap_panes(&mut self.layout, focused, neighbor) && self.layout_mode.is_automatic()
        {
            self.layout_mode = LayoutMode::Custom(CustomLayout);
        }
    }

    /// Replace the layout tree with `tree`, keeping every pane's names. See
    /// [`layout::carry_pane_names`] for why a bare assignment loses renames.
    pub fn replace_layout(&mut self, mut tree: LayoutNode) {
        layout::carry_pane_names(&self.layout, &mut tree);
        self.layout = tree;
    }

    /// Whether [`Tab::place_auto`] can place a pane here. A `Custom` tab
    /// places it by splitting its focused pane, which fails when that pane is
    /// missing from the tree.
    pub fn can_place_auto(&self) -> bool {
        self.layout_mode.is_automatic()
            || layout::all_pane_ids(&self.layout).contains(&self.focused_pane)
    }

    /// Lay out `pane` the way `PanePlacement::Auto` places a new pane: an
    /// automatic tab is rebuilt with it, a `Custom` tab gets a vertical split
    /// of its focused pane. `pane` must already be in `pane_order`, because an
    /// automatic rebuild reads it. Returns `false` when the split found no
    /// focused pane to split; [`Tab::can_place_auto`] answers that in advance.
    pub fn place_auto(&mut self, pane: PaneId) -> bool {
        if self.layout_mode.is_automatic() {
            let tree = self.layout_mode.build_tree(&self.pane_order, pane);
            self.replace_layout(tree);
            true
        } else {
            self.layout.split_vertical(self.focused_pane, pane)
        }
    }

    /// Focus a pane that was just added to this tab. This releases the zoom,
    /// because a zoom would hide the new arrangement behind one pane.
    ///
    /// While the tab's popup is visible the focus stays where it is: hiding
    /// the popup returns input to `focused_pane`, which is the pane the user
    /// was on before the popup opened, not one added from elsewhere meanwhile.
    pub fn focus_new_pane(&mut self, pane: PaneId) {
        self.zoomed_pane = None;
        if self.popup_visible {
            log::debug!("session: pane {pane} added under a visible popup, focus stays");
            return;
        }
        self.focus_pane(pane);
    }

    /// **The one answer to "which panes does this tab own".**
    ///
    /// `pane_order` and the layout tree are two views of the same set (see
    /// [`Session::check_structural_invariant`]); consumers that picked one side
    /// at random used to disagree when the two drifted -- a restored session
    /// could silently get no PTY for a pane, or a View cell no title. Everything
    /// that just needs the membership goes through here, in insertion order (the
    /// order automatic layouts rebuild from). The popup pane is deliberately in
    /// neither side and so is never returned.
    pub fn panes(&self) -> &[PaneId] {
        &self.pane_order
    }

    /// The layout to render and size this tab with: the real tree, or -- while a
    /// pane is zoomed -- a synthetic single-pane stack holding the **zoomed**
    /// pane, so it owns the whole area.
    ///
    /// The zoom substitution is exactly this and nowhere else: the render path,
    /// the pane-rect math and the PTY sizing all take their layout from here, so
    /// they can never disagree about how many panes there are (a disagreement is
    /// what made a zoomed *stacked* pane's PTY one row shorter than the area
    /// painted for it under the tmux border style).
    pub fn effective_layout(&self) -> std::borrow::Cow<'_, LayoutNode> {
        match self.zoomed_pane {
            // A float zoom does not reshape the layout: the floated pane keeps
            // its slot and every other pane keeps its rect.
            Some(_) if self.zoom_mode == ZoomMode::Float => {
                std::borrow::Cow::Borrowed(&self.layout)
            }
            Some(zoomed) => {
                let mut stack = LayoutNode::new_stack(zoomed);
                layout::carry_pane_names(&self.layout, &mut stack);
                std::borrow::Cow::Owned(stack)
            }
            None => std::borrow::Cow::Borrowed(&self.layout),
        }
    }

    /// How this tab draws its stacks under the `configured` style. Automatic
    /// Monocle keeps the tab strip under either one. The mode decides and not
    /// the tree, because Monocle builds an ordinary stack and a tab that ejects
    /// to Custom keeps that same tree as a stack of its own.
    pub fn stack_style(&self, configured: StackStyle) -> StackStyle {
        match self.layout_mode {
            LayoutMode::Monocle(_) => StackStyle::Tabs,
            _ => configured,
        }
    }

    /// Flip the tab's zoom, returning whether the zoom state actually changed.
    ///
    /// **Disengaging always works; only engaging can be refused.** `Monocle`
    /// already paints one pane full-area, so *taking* a zoom there is
    /// redundant (a float zoom is not, so it is taken there) -- but
    /// *releasing* one is not, and refusing it is a trap:
    /// `zoomed_pane` outranks the mode in [`Tab::effective_layout`], so a tab
    /// zoomed in another mode and then cycled into `Monocle` would stay stuck
    /// on that one pane with no way back, for every attached client (the zoom
    /// is session state, not client state) and across a save/restore (both
    /// fields persist). That is exactly how a session became permanently
    /// "zoomed in and unable to zoom out" on one machine and looked the same
    /// way from another.
    pub fn toggle_zoom(&mut self, mode: ZoomMode) -> bool {
        if self.zoomed_pane.is_some() {
            self.zoomed_pane = None;
            true
        } else if mode == ZoomMode::Fullscreen && matches!(self.layout_mode, LayoutMode::Monocle(_))
        {
            false
        } else {
            self.zoomed_pane = Some(self.focused_pane);
            self.zoom_mode = mode;
            // Done here, in the same borrow that takes the float, so no other
            // client can open the popup between the two steps.
            if mode == ZoomMode::Float {
                self.popup_visible = false;
            }
            true
        }
    }

    /// The pane shown as a float zoom, `None` when the tab is not zoomed or is
    /// zoomed fullscreen.
    pub fn float_zoomed(&self) -> Option<PaneId> {
        self.zoomed_pane
            .filter(|_| self.zoom_mode == ZoomMode::Float)
    }

    /// Release a float zoom, leaving a fullscreen zoom alone. Returns whether
    /// one was released.
    pub fn release_float_zoom(&mut self) -> bool {
        let floated = self.float_zoomed().is_some();
        if floated {
            self.zoomed_pane = None;
        }
        floated
    }

    /// Move focus to `pane_id`, carrying an active zoom along with it.
    ///
    /// `zoomed_pane` names the pane that is actually painted full-area, so it
    /// must follow focus: "zoom, then step to the next pane in the stack" keeps
    /// showing the pane you are typing into. Every focus change *within* a
    /// zoomed tab goes through here so the id can never go stale behind the
    /// zoom.
    ///
    /// The stack's `active` index follows focus for the same reason. Input goes
    /// to `focused_pane`, but the compositor paints each stack's `active` pane.
    /// If only `focused_pane` moved, a jump by id into a stack (for example a
    /// `SessionSwitchPane` in Monocle) would type into a pane that the user
    /// cannot see. [`check_structural_invariant`] asserts the two agree.
    pub fn focus_pane(&mut self, pane_id: PaneId) {
        self.focused_pane = pane_id;
        self.layout.activate(pane_id);
        if self.zoomed_pane.is_some() {
            self.zoomed_pane = Some(pane_id);
        }
    }

    /// Make `pane_order` agree with the layout tree, keeping the existing order
    /// for the panes both sides know about.
    ///
    /// Only meaningful on deserialized state: `pane_order` is `#[serde(default)]`,
    /// so a state file written before the field existed restores an empty order
    /// with a fully populated tree. Repairing on the way in means the live
    /// invariant holds from the first frame and both consumers of the pane set
    /// see the same panes.
    pub fn reconcile_pane_order(&mut self) {
        let tree: Vec<PaneId> = layout::all_pane_ids(&self.layout);
        let tree_set: HashSet<PaneId> = tree.iter().copied().collect();
        let mut seen: HashSet<PaneId> = HashSet::new();
        let mut repaired: Vec<PaneId> = Vec::new();
        for &id in &self.pane_order {
            if tree_set.contains(&id) && seen.insert(id) {
                repaired.push(id);
            }
        }
        for id in tree {
            if seen.insert(id) {
                repaired.push(id);
            }
        }
        if repaired != self.pane_order {
            log::warn!(
                "tab {}: repaired pane_order {:?} -> {repaired:?}",
                self.id,
                self.pane_order
            );
            self.pane_order = repaired;
        }
        if let Some(zoomed) = self.zoomed_pane {
            if !self.pane_order.contains(&zoomed) {
                log::warn!("tab {}: dropped stale zoomed_pane {zoomed}", self.id);
                self.zoomed_pane = None;
            }
        }
        // A restored state file can hold a focused pane hidden behind another
        // in its stack. Showing it here makes the invariant hold from the
        // first frame instead of from the first focus change.
        self.layout.activate(self.focused_pane);
    }
}

/// Return true if a tab currently in [`TabActivity::Activity`] should be
/// promoted to [`TabActivity::Silent`] given the current time `now` and the
/// silence `threshold`.
///
/// Pure and deterministic: takes an injected `now` so the promotion logic can
/// be unit-tested without real sleeps. Only `Activity` is eligible — `Bell`
/// stays `Bell`, and `None`/`Silent` are never promoted.
pub fn should_promote_to_silent(
    activity: TabActivity,
    last_output: Option<Instant>,
    now: Instant,
    threshold: Duration,
) -> bool {
    matches!(activity, TabActivity::Activity)
        && last_output
            .map(|t| now.duration_since(t) >= threshold)
            .unwrap_or(false)
}

fn default_border_style() -> BorderStyle {
    BorderStyle::ZellijStyle
}

/// **The hard structural invariant, as a reusable check.**
///
/// A tab's popup pane is a real PTY that must never be spliced into the layout: if
/// it ever landed in a `pane_order`, a layout tree, or a `zoomed_pane`, then
/// `PaneMove*`/`SetMaster`/an automatic rebuild/a stack splice could capture it
/// and it would start taking space in (or replace) the layout. And the two
/// views of a tab's pane set must not drift, since different consumers read
/// different sides (see [`Tab::panes`]).
///
/// Checks, for **every** tab of `sess`:
/// 1. no tab's `popup_pane` is in `tab.pane_order`;
/// 2. no tab's `popup_pane` is in the tab's layout tree;
/// 3. `tab.zoomed_pane` is not a popup;
/// 4. the layout tree's pane set == `pane_order`'s set, with no duplicates
///    (the structural health check: catches orphans and dupes whether or not a
///    popup is involved);
/// 5. `tab.zoomed_pane`, when set, names a pane the tab still owns -- the id is
///    honoured by the render/sizing paths, so a stale one would paint a dead
///    pane full-screen.
///
/// 6. `tab.focused_pane`, when the tree holds it, is the active (painted) pane
///    of its stack. Input goes to the focused pane, so a hidden focused pane
///    takes keystrokes the user cannot see (see [`Tab::focus_pane`]). A focused
///    pane missing from the tree is not a violation here: `Tab::can_place_auto`
///    already treats that state as reachable.
///
/// 7. a tab does not show a float zoom and its popup at once: both are boxes
///    over the layout, and opening either closes the other.
///
/// Returns the first violation as a message rather than panicking, so
/// production code can `debug_assert` on it (see [`debug_check_invariant`]) and
/// tests can turn it into a hard assertion.
pub fn check_structural_invariant(sess: &Session) -> Result<(), String> {
    for (i, tab) in sess.tabs.iter().enumerate() {
        let tree_panes = layout::all_pane_ids(&tab.layout);
        let tree_set: HashSet<PaneId> = tree_panes.iter().copied().collect();
        let order_set: HashSet<PaneId> = tab.pane_order.iter().copied().collect();

        for popup in sess.tabs.iter().filter_map(|t| t.popup_pane) {
            if tab.pane_order.contains(&popup) {
                return Err(format!(
                    "popup pane {popup} leaked into tab {i} pane_order {:?}",
                    tab.pane_order
                ));
            }
            if tree_set.contains(&popup) {
                return Err(format!(
                    "popup pane {popup} leaked into tab {i} layout tree {tree_panes:?}"
                ));
            }
            if tab.zoomed_pane == Some(popup) {
                return Err(format!("popup pane {popup} became tab {i}'s zoomed_pane"));
            }
        }

        if tree_panes.len() != tree_set.len() {
            return Err(format!(
                "tab {i} layout tree has duplicate panes: {tree_panes:?}"
            ));
        }
        if tab.pane_order.len() != order_set.len() {
            return Err(format!(
                "tab {i} pane_order has duplicates: {:?}",
                tab.pane_order
            ));
        }
        if tree_set != order_set {
            return Err(format!(
                "tab {i} layout tree {tree_panes:?} and pane_order {:?} disagree",
                tab.pane_order
            ));
        }
        if let Some(zoomed) = tab.zoomed_pane {
            if !order_set.contains(&zoomed) {
                return Err(format!(
                    "tab {i} zoomed_pane {zoomed} is not one of its panes {:?}",
                    tab.pane_order
                ));
            }
        }
        if tab.float_zoomed().is_some() && tab.popup_visible {
            return Err(format!("tab {i} shows a float zoom and its popup at once"));
        }
        let visible = layout::active_pane_ids(&tab.layout);
        if tree_set.contains(&tab.focused_pane) && !visible.contains(&tab.focused_pane) {
            return Err(format!(
                "tab {i} focused_pane {} is hidden in its stack (visible: {visible:?})",
                tab.focused_pane
            ));
        }
    }
    Ok(())
}

/// Debug-build guard over [`check_structural_invariant`], called after every
/// structural mutation of a session (pane create/close, layout rebuilds). A
/// violation is a programming error in the mutation that just ran, so it panics
/// in debug/test builds and costs nothing in release.
pub fn debug_check_invariant(sess: &Session, context: &str) {
    if cfg!(debug_assertions) {
        if let Err(e) = check_structural_invariant(sess) {
            panic!("[{context}] session '{}': {e}", sess.name);
        }
    }
}

/// [`check_structural_invariant`] as a hard assertion, for tests.
#[cfg(test)]
pub(crate) fn assert_popup_invariant(sess: &Session, context: &str) {
    if let Err(e) = check_structural_invariant(sess) {
        panic!("[{context}] {e}");
    }
}

/// Where [`ServerState::move_pane_to_tab`] puts the pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MoveTarget {
    Tab(TabId),
    NewTab,
}

impl From<Option<TabId>> for MoveTarget {
    fn from(tab_id: Option<TabId>) -> Self {
        match tab_id {
            Some(id) => MoveTarget::Tab(id),
            None => MoveTarget::NewTab,
        }
    }
}

/// A [`MoveTarget`] plus the session it is in. Tab ids are unique across the
/// server, so `Tab(id)` alone finds its tab in any session. `session` names the
/// session a `NewTab` is created in (`None` means the source session). For
/// `Tab(id)` it is a cross-check: a tab that is not in the named session is
/// refused, because a client that read a stale tree must not move a pane into
/// a session it did not choose.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MoveRequest {
    pub target: MoveTarget,
    pub session: Option<String>,
}

#[cfg(test)]
impl From<MoveTarget> for MoveRequest {
    fn from(target: MoveTarget) -> Self {
        MoveRequest {
            target,
            session: None,
        }
    }
}

impl From<(Option<TabId>, Option<String>)> for MoveRequest {
    fn from((tab_id, session): (Option<TabId>, Option<String>)) -> Self {
        MoveRequest {
            target: tab_id.into(),
            session,
        }
    }
}

/// Where [`ServerState::move_pane_to_tab`] put the pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MoveOutcome {
    pub target_session: String,
    pub target_idx: usize,
    /// `Some` when the move emptied the source session and removed it. It holds
    /// the panes the caller must reap: the popups of the removed session's tabs,
    /// which are in no tab's tree, so nothing else reclaims their PTYs.
    pub source_removed: Option<Vec<PaneId>>,
    /// The popup of the source tab when the move emptied that tab and removed
    /// it from a session that survives. The caller must reap it for the same
    /// reason as `source_removed`.
    pub source_tab_popup: Option<PaneId>,
}

/// Why [`ServerState::move_pane_to_tab`] left the state untouched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MoveRefused {
    NoSession,
    /// The daemon's popup guard in `handle_command` blocks the command before
    /// it reaches this function, so that guard is the primary check. This
    /// variant keeps the public function safe for a caller that skips the
    /// guard. While the active tab's popup is shown, the user works in the
    /// popup, so the tab's focused pane is not the pane they asked to move.
    PopupVisible,
    PaneNotInAnyTab,
    TargetNotFound,
    TargetSessionMismatch,
    TargetIsSourceTab,
    TargetIsSourceSession,
    SolePaneInSoleTab,
    TargetLayoutMissingFocus,
}

/// What [`ServerState::move_tab_to_session`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabMoveOutcome {
    /// Every pane the tab took with it, popup included.
    pub panes: Vec<PaneId>,
    /// The move emptied the source and removed it.
    pub source_removed: bool,
}

struct MovePlan {
    source_idx: usize,
    target_session: SessionId,
    /// `None` when the pane goes to a new tab.
    target_idx: Option<usize>,
}

enum Destination {
    Existing(usize),
    New(TabId),
}

impl ServerState {
    /// Create a new empty server state.
    pub fn new() -> Self {
        ServerState {
            folders: HashMap::new(),
            sessions: HashMap::new(),
            next_pane_id: 1,
            next_tab_id: 1,
            views: Vec::new(),
            next_view_id: 1,
            state_id: None,
        }
    }

    // -- Shared view registry ------------------------------------------------
    //
    // Pure mutators over the view registry. Each returns enough for
    // the daemon to decide what to send; the daemon owns the `ViewList`
    // broadcast. `find_view_mut` centralises the fail-silent "unknown id" path
    // so every handler is index/id safe (no panics on a stale view/cell id).

    /// Allocate the next [`ViewId`], guarding against a deserialize that reset
    /// the counter to 0 so ids stay 1-based within a run.
    fn next_view_id(&mut self) -> ViewId {
        if self.next_view_id == 0 {
            self.next_view_id = 1;
        }
        let id = self.next_view_id;
        self.next_view_id += 1;
        id
    }

    fn find_view_mut(&mut self, id: ViewId) -> Option<&mut ServerView> {
        self.views.iter_mut().find(|v| v.id == id)
    }

    /// Create a new empty view named `name`, returning its id. Grid unless
    /// `enabled` excludes it.
    pub fn view_create(&mut self, name: String, enabled: &EnabledLayouts) -> ViewId {
        let id = self.next_view_id();
        let layout = enabled.or_first(LayoutMode::Grid(GridLayout));
        self.views.push(ServerView::new(id, name, layout));
        id
    }

    /// Clear the [`CellPending::Dormant`] marker of every Local cell on one of
    /// `panes`, the panes of a session just resurrected. Returns whether any
    /// cell changed.
    pub fn view_wake_dormant_cells(&mut self, panes: &HashSet<PaneId>) -> bool {
        let mut changed = false;
        for c in self.views.iter_mut().flat_map(|v| v.cells.iter_mut()) {
            if c.conn == ConnDescriptor::Local
                && c.pending == Some(CellPending::Dormant)
                && panes.contains(&c.pane_id)
            {
                c.pending = None;
                changed = true;
            }
        }
        changed
    }

    /// Apply one client's verdict on the pending Remote cells of view `id`:
    /// `live` clears the marker, `dormant` marks the cell
    /// [`CellPending::Dormant`], and `gone` removes it, deleting the view when
    /// no cell is left. Only a Remote cell that is still pending is touched, so
    /// the first verdict for a cell wins and a repeat, a Local cell, an
    /// unknown cell or an unknown view change nothing. Every connected client
    /// verifies on its own, and this guard is what makes that safe.
    pub fn view_apply_verdict(
        &mut self,
        id: ViewId,
        live: &[CellId],
        dormant: &[CellId],
        gone: &[CellId],
    ) -> VerdictOutcome {
        let mut out = VerdictOutcome::default();
        let Some(v) = self.find_view_mut(id) else {
            return out;
        };
        let pending_remote = |v: &ServerView, cell_id: CellId| {
            v.cells.iter().position(|c| {
                c.id == cell_id && c.conn != ConnDescriptor::Local && c.pending.is_some()
            })
        };
        for &cell_id in live {
            if let Some(i) = pending_remote(v, cell_id) {
                v.cells[i].pending = None;
                out.live += 1;
            }
        }
        for &cell_id in dormant {
            if let Some(i) = pending_remote(v, cell_id) {
                if v.cells[i].pending != Some(CellPending::Dormant) {
                    v.cells[i].pending = Some(CellPending::Dormant);
                    out.dormant += 1;
                }
            }
        }
        for &cell_id in gone {
            if pending_remote(v, cell_id).is_some() {
                v.remove_cell(cell_id);
                out.gone += 1;
            }
        }
        if out.gone > 0 && v.cells.is_empty() {
            self.views.retain(|v| v.id != id);
            out.view_dropped = true;
        }
        out
    }

    /// Delete view `id`. Returns whether it existed.
    pub fn view_delete(&mut self, id: ViewId) -> bool {
        let before = self.views.len();
        self.views.retain(|v| v.id != id);
        self.views.len() != before
    }

    /// Rename view `id`. Returns whether the view exists. A rename to the same
    /// name still counts, because clients use it to ask for a fresh
    /// `ViewList`.
    pub fn view_rename(&mut self, id: ViewId, name: String) -> bool {
        let Some(v) = self.find_view_mut(id) else {
            return false;
        };
        v.name = name;
        true
    }

    /// Append cells aliasing the given `(conn, pane_id)` pairs to view `id`,
    /// each assigned a fresh stable [`CellId`]. When a `custom_tree` is active,
    /// each new cell is spliced into it by splitting the focused (else last)
    /// leaf — mirroring `ClientView::add_cell` so the manual arrangement
    /// survives the add. Fail-silent if the view is absent.
    pub fn view_add_cells(
        &mut self,
        id: ViewId,
        cells: Vec<(ConnDescriptor, PaneId)>,
        remote_state_ids: &HashMap<String, String>,
    ) -> bool {
        if cells.is_empty() {
            return false;
        }
        let Some(v) = self.find_view_mut(id) else {
            return false;
        };
        {
            v.release_float_zoom();
            for (conn, pane_id) in cells {
                let cell_id = v.next_cell_id;
                v.next_cell_id += 1;
                // Choose the split target BEFORE pushing, so `focused` still
                // indexes an existing cell (mirrors the client).
                let target = v
                    .cells
                    .get(v.focused)
                    .or_else(|| v.cells.last())
                    .map(|c| c.id);
                let origin = match &conn {
                    ConnDescriptor::Remote(name) => remote_state_ids.get(name).cloned(),
                    ConnDescriptor::Local => None,
                };
                v.cells.push(ServerViewCell {
                    id: cell_id,
                    conn,
                    pane_id,
                    pending: None,
                    origin,
                });
                if let (Some(tree), Some(target_id)) = (v.custom_tree.as_mut(), target) {
                    tree.split_vertical(target_id, cell_id);
                }
            }
        }
        true
    }

    /// Remove cell `cell_id` from view `id` through [`ServerView::remove_cell`].
    /// A view left with no cells stays: an empty view is a normal state at run
    /// time, which `ViewCreate` makes before `ViewAddCells`. Fail-silent on an
    /// unknown view or cell.
    pub fn view_remove_cell(&mut self, id: ViewId, cell_id: CellId) -> bool {
        self.find_view_mut(id)
            .is_some_and(|v| v.remove_cell(cell_id))
    }

    /// Drop every Local cell whose pane did not come back from a restore, and
    /// every view left with no cells, including one that was saved empty. A
    /// kept Local cell whose pane is only in a dormant session is marked
    /// [`CellPending::Dormant`] until its session is resurrected. `live` and
    /// `dormant` are the pane ids in the layout trees of the live and of the
    /// dormant sessions. Popup panes are in neither, because a popup is not
    /// restored. Every Remote cell is kept and marked
    /// [`CellPending::Unverified`], because only a client can reach a remote;
    /// a client's [`Self::view_apply_verdict`] resolves it. Runs once, at
    /// startup.
    pub fn prune_restored_views(
        &mut self,
        live: &HashSet<PaneId>,
        dormant: &HashSet<PaneId>,
    ) -> ViewPruneReport {
        let mut report = ViewPruneReport::default();
        for v in &mut self.views {
            let total = v.cells.len();
            let dead: Vec<CellId> = v
                .cells
                .iter()
                .filter(|c| {
                    c.conn == ConnDescriptor::Local
                        && !live.contains(&c.pane_id)
                        && !dormant.contains(&c.pane_id)
                })
                .map(|c| c.id)
                .collect();
            for cell_id in &dead {
                v.remove_cell(*cell_id);
            }
            // A build without view stacks can save a focused cell that its
            // stack hides.
            v.show_focused();
            for c in &mut v.cells {
                if c.conn != ConnDescriptor::Local {
                    c.pending = Some(CellPending::Unverified);
                    report.unverified_cells += 1;
                } else if !live.contains(&c.pane_id) {
                    c.pending = Some(CellPending::Dormant);
                    report.dormant_cells += 1;
                }
            }
            report.cells += total;
            report.dropped_cells += dead.len();
            if v.cells.is_empty() {
                report.dropped_views.push(v.id);
            } else if !dead.is_empty() {
                report.pruned_views.push((v.id, v.cells.len(), total));
            }
        }
        self.views.retain(|v| !v.cells.is_empty());
        report.views = self.views.len() + report.dropped_views.len();
        report
    }

    /// Focus cell `cell_id` within view `id`. Moving to another cell ends a
    /// float, which would otherwise move to the cell focused, and a fullscreen
    /// zoom follows focus. Returns whether focus moved.
    pub fn view_set_focus(&mut self, id: ViewId, cell_id: CellId) -> bool {
        let Some(v) = self.find_view_mut(id) else {
            return false;
        };
        match v.index_of_id(cell_id) {
            Some(idx) if idx != v.focused => {
                v.release_float_zoom();
                v.focused = idx;
                v.show_focused();
                true
            }
            _ => false,
        }
    }

    /// Cycle view `id` to the next automatic layout `enabled` allows, dropping
    /// any custom tree.
    pub fn view_cycle_layout(&mut self, id: ViewId, enabled: &EnabledLayouts) -> bool {
        let Some(v) = self.find_view_mut(id) else {
            return false;
        };
        let next = v.layout.next_enabled(enabled);
        v.set_layout(next);
        true
    }

    /// The layouts view `id` can be switched to, in the order
    /// [`Self::view_cycle_layout`] visits them, and the name of its layout now.
    /// Custom is never offered: the cycle cannot reach it and a view keeps no
    /// manual arrangement to return to once it leaves one.
    pub fn view_layout_choices(
        &self,
        id: ViewId,
        enabled: &EnabledLayouts,
    ) -> Option<(Vec<String>, String)> {
        let v = self.views.iter().find(|v| v.id == id)?;
        Some((enabled.automatic_names(), v.layout_name().to_string()))
    }

    /// Switch view `id` to the automatic layout `name`, dropping any custom
    /// tree as [`Self::view_cycle_layout`] does. `Ok(false)` when the view
    /// already shows that layout, and `Err` names why the request is refused.
    pub fn view_set_layout(
        &mut self,
        id: ViewId,
        name: &str,
        enabled: &EnabledLayouts,
    ) -> Result<bool, &'static str> {
        let v = self.find_view_mut(id).ok_or("no such view")?;
        let mode = LayoutMode::from_name(name).ok_or("unknown layout")?;
        if !mode.is_automatic() {
            return Err("custom is not offered for a view");
        }
        if name == v.layout_name() {
            return Ok(false);
        }
        if !enabled.allows(&mode) {
            return Err("disabled under [layouts]");
        }
        v.set_layout(mode);
        Ok(true)
    }

    /// Toggle focus-cell zoom for view `id`, as [`Tab::toggle_zoom`] does for a
    /// tab: a zoom of either kind is released whatever `mode` says, and only
    /// taking one can be refused. `Err` names why.
    pub fn view_toggle_zoom(&mut self, id: ViewId, mode: ZoomMode) -> Result<(), &'static str> {
        let v = self.find_view_mut(id).ok_or("no such view")?;
        if v.zoom.is_some() {
            v.zoom = None;
        } else if mode == ZoomMode::Fullscreen && v.is_monocle() {
            return Err("Monocle is already full-area");
        } else {
            v.zoom = Some(mode);
        }
        Ok(())
    }

    /// End view `id`'s float zoom. Returns whether one was released.
    pub fn view_release_float(&mut self, id: ViewId) -> bool {
        self.find_view_mut(id)
            .is_some_and(ServerView::release_float_zoom)
    }

    /// Promote view `id`'s focused cell into the master slot. A view that shows
    /// a master layout keeps its `position`, and any other view, a
    /// hand-arranged one included, goes to the centred `master`. Mirrors
    /// `RemuxCommand::SetMaster` on a real tab: the promotion rebuilds the
    /// arrangement, so any manual tree is dropped (a view has no
    /// `saved_custom_layout` slot, exactly as `view_cycle_layout` drops it) and
    /// the zoom is released. Returns false, changing nothing, for an unknown or
    /// empty view.
    pub fn view_set_master(&mut self, id: ViewId) -> bool {
        let v = match self.find_view_mut(id) {
            Some(v) => v,
            None => return false,
        };
        if v.cells.is_empty() {
            return false;
        }
        let focused = v.focused_id();
        let shows_master = v.custom_tree.is_none() && matches!(v.layout, LayoutMode::Master(_));
        v.custom_tree = None;
        v.zoom = None;
        if !shows_master {
            v.layout = LayoutMode::Master(MasterLayout::default());
        }
        if let LayoutMode::Master(ref mut master) = v.layout {
            master.master_pane = Some(focused);
        }
        true
    }

    /// Resize cell `cell_id` in view `id` by `amount` percent toward `dir`.
    /// Mirrors the client's convention verbatim: Left/Right adjust a Vertical
    /// split, Up/Down a Horizontal one; a fresh custom tree is seeded on first
    /// resize and reverted if the resize changes nothing. Area-independent
    /// (`LayoutNode::resize` walks ratios, no geometry). Returns whether the
    /// arrangement changed.
    pub fn view_resize_cell(
        &mut self,
        id: ViewId,
        cell_id: CellId,
        dir: FocusDirection,
        amount: u16,
    ) -> bool {
        let v = match self.find_view_mut(id) {
            Some(v) => v,
            None => return false,
        };
        if v.cells.is_empty() || v.index_of_id(cell_id).is_none() {
            return false;
        }
        let (direction, delta) = match dir {
            FocusDirection::Left => (Direction::Vertical, -(amount as f32) / 100.0),
            FocusDirection::Right => (Direction::Vertical, amount as f32 / 100.0),
            FocusDirection::Up => (Direction::Horizontal, -(amount as f32) / 100.0),
            FocusDirection::Down => (Direction::Horizontal, amount as f32 / 100.0),
        };
        let had_tree = v.custom_tree.is_some();
        if !had_tree {
            v.custom_tree = Some(v.auto_tree());
        }
        let changed = v
            .custom_tree
            .as_mut()
            .map(|t| t.resize(cell_id, direction, delta))
            .unwrap_or(false);
        if !changed && !had_tree {
            v.custom_tree = None;
        }
        changed
    }

    /// Set the ratio of the split at `path` in view `id`'s tree. `direction`
    /// and `sides`, the cells under each child, must match the split there, so
    /// a path read off a tree that has since changed is refused rather than
    /// applied to another split.
    pub fn view_set_split_ratio(
        &mut self,
        id: ViewId,
        path: &[bool],
        direction: Direction,
        sides: (&[CellId], &[CellId]),
        ratio: f32,
    ) -> bool {
        if ratio.is_nan() {
            return false;
        }
        let Some(v) = self.find_view_mut(id) else {
            return false;
        };
        if v.cells.is_empty() {
            return false;
        }
        let had_tree = v.custom_tree.is_some();
        if !had_tree {
            v.custom_tree = Some(v.auto_tree());
        }
        let Some(tree) = v.custom_tree.as_mut() else {
            return false;
        };
        let same = |node: &LayoutNode, want: &[CellId]| {
            let mut have = layout::all_pane_ids(node);
            let mut want = want.to_vec();
            have.sort_unstable();
            want.sort_unstable();
            have == want
        };
        let changed = match layout::node_at(tree, path) {
            Some(LayoutNode::Split {
                direction: d,
                ratio: old,
                first,
                second,
            }) if *d == direction && same(first, sides.0) && same(second, sides.1) => {
                let old = *old;
                layout::set_split_ratio(tree, path, ratio)
                    && layout::split_ratio(tree, path) != Some(old)
            }
            _ => false,
        };
        if !changed && !had_tree {
            v.custom_tree = None;
        }
        changed
    }

    /// Move the focused cell `cell_id` of view `id` into the stack of cell
    /// `target`, as its shown member. A hand arrangement, so the view becomes
    /// Custom and any zoom is released, as in a tab. `Err` names why nothing
    /// changed.
    pub fn view_stack_cell(
        &mut self,
        id: ViewId,
        cell_id: CellId,
        target: CellId,
    ) -> Result<(), &'static str> {
        let v = self.find_view_mut(id).ok_or("no such view")?;
        if cell_id == target {
            return Err("a cell cannot stack onto itself");
        }
        if v.index_of_id(cell_id).is_none() || v.index_of_id(target).is_none() {
            return Err("no such cell");
        }
        v.rearrange(cell_id, "already in one stack", |tree| {
            layout::move_pane_into_stack(tree, cell_id, target)
        })
    }

    /// Take cell `cell_id` of view `id` out of the stack it shares, into a slot
    /// of its own on the `dir` side, and focus it. In automatic Monocle the one
    /// stack holds every cell, so this leaves that stack beside the cell.
    pub fn view_unstack_cell(
        &mut self,
        id: ViewId,
        cell_id: CellId,
        dir: FocusDirection,
    ) -> Result<(), &'static str> {
        let v = self.find_view_mut(id).ok_or("no such view")?;
        v.unstack_cell(cell_id, dir)
    }

    /// Move cell `cell_id` in view `id` toward `dir`. In a stack of several it
    /// moves along the stack and, at the end, leaves it as
    /// [`Self::view_unstack_cell`] does. Otherwise it swaps with the spatial
    /// neighbor in `dir` if one exists, else relocates to that edge. Mirrors the
    /// tab's `PaneMove` semantics: under an automatic layout a swap reorders
    /// `cells` and keeps the layout, while a relocate ejects to Custom. `area`
    /// is the reference geometry the neighbor search runs in.
    ///
    /// Phase-2 TODO: `area` is supplied by the daemon from the min across
    /// currently-connected clients, so the same `ViewMoveCell` can pick a
    /// different neighbor depending on who is connected. A shared view needs its
    /// own canonical area; wire that in when the client interaction is rebuilt.
    /// Returns whether the cell moved.
    pub fn view_move_cell(
        &mut self,
        id: ViewId,
        cell_id: CellId,
        dir: FocusDirection,
        area: Rect,
    ) -> bool {
        let v = match self.find_view_mut(id) {
            Some(v) => v,
            None => return false,
        };
        if v.cells.is_empty() || v.index_of_id(cell_id).is_none() {
            return false;
        }
        let had_tree = v.custom_tree.is_some();
        let mut tree = v.custom_tree.take().unwrap_or_else(|| v.auto_tree());
        let shift = layout::shift_in_stack(&mut tree, cell_id, dir.clone());
        match shift {
            StackShift::Moved(_) if had_tree => {
                v.custom_tree = Some(tree);
                v.show_focused();
                return true;
            }
            // Monocle is the only automatic layout that stacks, and it copies
            // `cells` into its stack in order, so the same swap there keeps the
            // view automatic.
            StackShift::Moved(other) => {
                let focused = v.focused_id();
                if let (Some(a), Some(b)) = (v.index_of_id(cell_id), v.index_of_id(other)) {
                    v.cells.swap(a, b);
                }
                v.focused = v.index_of_id(focused).unwrap_or(v.focused);
                return true;
            }
            StackShift::AtEdge => {
                if had_tree {
                    v.custom_tree = Some(tree);
                }
                return v.unstack_cell(cell_id, dir).is_ok();
            }
            StackShift::NotStacked => {}
        }
        let moved = match find_neighbor(&tree, area, cell_id, dir.clone(), 0) {
            Some(neighbor) => {
                if !had_tree {
                    let order: Vec<CellId> = v.cells.iter().map(|c| c.id).collect();
                    let focused = v.focused_id();
                    if let Some(swap) = layout::swap_in_build_order(
                        &v.layout, &order, focused, &tree, area, cell_id, neighbor,
                    ) {
                        v.cells.swap(swap.i, swap.j);
                        v.layout = swap.mode;
                        v.focused = v.index_of_id(focused).unwrap_or(v.focused);
                        return true;
                    }
                }
                swap_panes(&mut tree, cell_id, neighbor)
            }
            None => match relocate_pane_to_edge(&tree, cell_id, dir) {
                Some(relocated) => {
                    tree = relocated;
                    true
                }
                None => false,
            },
        };
        if moved || had_tree {
            v.custom_tree = Some(tree);
            v.show_focused();
        }
        moved
    }

    /// Allocate the next pane ID (monotonically increasing).
    pub fn next_pane_id(&mut self) -> PaneId {
        let id = self.next_pane_id;
        self.next_pane_id += 1;
        id
    }

    /// Allocate the next tab ID (monotonically increasing).
    fn next_tab_id(&mut self) -> TabId {
        let id = self.next_tab_id;
        self.next_tab_id += 1;
        id
    }

    /// Ensure the pane and tab ID counters are higher than any existing ID.
    ///
    /// This is used after restoring persisted state to guard against
    /// corruption where the counters might be lower than the max used ID.
    pub fn ensure_id_counters(&mut self) {
        let max_pane = self
            .sessions
            .values()
            .flat_map(|s| s.tabs.iter())
            .flat_map(|t| layout::all_pane_ids(&t.layout))
            .max()
            .unwrap_or(0);
        let max_tab = self
            .sessions
            .values()
            .flat_map(|s| s.tabs.iter())
            .map(|t| t.id)
            .max()
            .unwrap_or(0);
        if self.next_pane_id <= max_pane {
            self.next_pane_id = max_pane + 1;
        }
        if self.next_tab_id <= max_tab {
            self.next_tab_id = max_tab + 1;
        }
        self.ensure_view_counters();
    }

    /// Raise the view id counter above every view's id, and each view's cell
    /// id counter above its cells' ids. A client keys its cache by [`ViewId`]
    /// and a cell by [`CellId`], so a reused id would alias a deleted one.
    fn ensure_view_counters(&mut self) {
        let max_view = self.views.iter().map(|v| v.id).max().unwrap_or(0);
        if self.next_view_id <= max_view {
            self.next_view_id = max_view + 1;
        }
        for v in &mut self.views {
            let max_cell = v.cells.iter().map(|c| c.id).max().unwrap_or(0);
            if v.next_cell_id <= max_cell {
                v.next_cell_id = max_cell + 1;
            }
        }
    }

    /// Move the view registry and the `state_id` of a loaded state into this
    /// one, leaving `other` with neither. The dormant store must hold no views:
    /// a resurrect merges a dormant session into live state, and a view still
    /// in the store could come back after it was deleted.
    pub fn adopt_views_from(&mut self, other: &mut ServerState) {
        self.views = std::mem::take(&mut other.views);
        self.next_view_id = self.next_view_id.max(other.next_view_id);
        other.next_view_id = 1;
        if self.state_id.is_none() {
            self.state_id = other.state_id.take();
        }
        self.ensure_view_counters();
    }

    /// Every pane id in a tab's layout tree, in every session.
    pub fn layout_pane_ids(&self) -> HashSet<PaneId> {
        self.sessions
            .values()
            .flat_map(|s| s.tabs.iter())
            .flat_map(|t| layout::all_pane_ids(&t.layout))
            .collect()
    }

    /// Never issue a pane id at or below `id` from now on.
    pub fn reserve_pane_ids_through(&mut self, id: PaneId) {
        if self.next_pane_id <= id {
            self.next_pane_id = id.saturating_add(1);
        }
    }

    /// The id the next pane will get, without taking it.
    pub fn peek_next_pane_id(&self) -> PaneId {
        self.next_pane_id
    }

    /// Raise this state's pane/tab id counters so future allocations never
    /// collide with any id used by `other`.
    ///
    /// Used when a dormant snapshot is loaded alongside a fresh live state
    /// (`automatic_restore = false`): sessions created before a resurrect must
    /// allocate ids above the *entire* dormant id range, otherwise a
    /// resurrected pane/tab id would clash with a live one in the global pane
    /// map. Reserves above both `other`'s used ids and its own next counters.
    pub fn reserve_ids_above(&mut self, other: &ServerState) {
        let other_max_pane = other
            .sessions
            .values()
            .flat_map(|s| s.tabs.iter())
            .flat_map(|t| layout::all_pane_ids(&t.layout))
            .max()
            .unwrap_or(0)
            .max(other.next_pane_id.saturating_sub(1));
        let other_max_tab = other
            .sessions
            .values()
            .flat_map(|s| s.tabs.iter())
            .map(|t| t.id)
            .max()
            .unwrap_or(0)
            .max(other.next_tab_id.saturating_sub(1));
        if self.next_pane_id <= other_max_pane {
            self.next_pane_id = other_max_pane + 1;
        }
        if self.next_tab_id <= other_max_tab {
            self.next_tab_id = other_max_tab + 1;
        }
    }

    // -----------------------------------------------------------------------
    // Session CRUD
    // -----------------------------------------------------------------------

    /// Create a new session, optionally in a folder.
    ///
    /// The session starts with one tab containing one pane. If a folder is
    /// specified and does not exist, it is created automatically.
    ///
    /// Returns the initial pane ID.
    pub fn create_session(
        &mut self,
        name: &str,
        folder: Option<&str>,
        border_style: BorderStyle,
        layout_mode: LayoutMode,
    ) -> Result<PaneId> {
        log::debug!(
            "session: create_session name={:?}, folder={:?}",
            name,
            folder
        );

        if self.sessions.contains_key(name) {
            bail!("session '{}' already exists", name);
        }

        let pane_id = self.next_pane_id();
        let tab_id = self.next_tab_id();

        let folder_id = if let Some(folder_name) = folder {
            // Create folder if it doesn't exist.
            if !self.folders.contains_key(folder_name) {
                self.folders.insert(
                    folder_name.to_string(),
                    Folder {
                        name: folder_name.to_string(),
                        session_ids: Vec::new(),
                    },
                );
            }
            let f = self
                .folders
                .get_mut(folder_name)
                .expect("folder was just created or already exists");
            if !f.session_ids.contains(&name.to_string()) {
                f.session_ids.push(name.to_string());
            }
            Some(folder_name.to_string())
        } else {
            None
        };

        let tab = Tab::with_pane(tab_id, "Tab 1", pane_id, layout_mode);

        let session = Session {
            name: name.to_string(),
            folder: folder_id,
            tabs: vec![tab],
            active_tab: 0,
            border_style,
            rename_state: None,
        };

        self.sessions.insert(name.to_string(), session);
        Ok(pane_id)
    }

    /// Rename a session. The new name must be unique.
    pub fn rename_session(&mut self, old_name: &str, new_name: &str) -> Result<()> {
        log::debug!(
            "session: rename_session old={:?}, new={:?}",
            old_name,
            new_name
        );
        if old_name == new_name {
            return Ok(());
        }
        if self.sessions.contains_key(new_name) {
            bail!("session '{}' already exists", new_name);
        }
        let mut session = self
            .sessions
            .remove(old_name)
            .ok_or_else(|| anyhow::anyhow!("session '{}' not found", old_name))?;

        // Update folder reference.
        if let Some(ref folder_id) = session.folder {
            if let Some(folder) = self.folders.get_mut(folder_id) {
                if let Some(pos) = folder.session_ids.iter().position(|s| s == old_name) {
                    folder.session_ids[pos] = new_name.to_string();
                }
            }
        }

        session.name = new_name.to_string();
        self.sessions.insert(new_name.to_string(), session);
        Ok(())
    }

    /// Delete a session. Returns all pane IDs that need cleanup (e.g., PTY
    /// teardown).
    pub fn delete_session(&mut self, name: &str) -> Result<Vec<PaneId>> {
        log::debug!("session: delete_session name={:?}", name);
        let session = self
            .sessions
            .remove(name)
            .ok_or_else(|| anyhow::anyhow!("session '{}' not found", name))?;

        // Remove from folder.
        if let Some(ref folder_id) = session.folder {
            if let Some(folder) = self.folders.get_mut(folder_id) {
                folder.session_ids.retain(|s| s != name);
            }
        }

        // Collect all pane IDs across all tabs, plus every tab's popup pane:
        // they live outside every layout tree, so they would otherwise leak
        // their PTYs.
        let mut pane_ids = Vec::new();
        for tab in &session.tabs {
            pane_ids.extend(layout::all_pane_ids(&tab.layout));
            pane_ids.extend(tab.popup_pane);
        }

        Ok(pane_ids)
    }

    /// List all sessions with summary information.
    pub fn list_sessions(&self) -> Vec<SessionInfo> {
        let mut infos: Vec<SessionInfo> = self
            .sessions
            .values()
            .map(|s| {
                let pane_count: usize = s
                    .tabs
                    .iter()
                    .map(|t| layout::all_pane_ids(&t.layout).len())
                    .sum();
                SessionInfo {
                    name: s.name.clone(),
                    folder: s.folder.clone(),
                    tab_count: s.tabs.len(),
                    pane_count,
                }
            })
            .collect();
        infos.sort_by(|a, b| a.name.cmp(&b.name));
        infos
    }

    // -----------------------------------------------------------------------
    // Folder CRUD
    // -----------------------------------------------------------------------

    /// Create a new folder.
    pub fn create_folder(&mut self, name: &str) -> Result<()> {
        log::debug!("session: create_folder name={:?}", name);
        if self.folders.contains_key(name) {
            bail!("folder '{}' already exists", name);
        }
        self.folders.insert(
            name.to_string(),
            Folder {
                name: name.to_string(),
                session_ids: Vec::new(),
            },
        );
        Ok(())
    }

    /// Rename a folder.
    pub fn rename_folder(&mut self, old_name: &str, new_name: &str) -> Result<()> {
        log::debug!(
            "session: rename_folder old={:?}, new={:?}",
            old_name,
            new_name
        );
        if old_name == new_name {
            return Ok(());
        }
        if new_name.is_empty() {
            bail!("a folder needs a name");
        }
        if self.folders.contains_key(new_name) {
            bail!("folder '{}' already exists", new_name);
        }
        let mut folder = self
            .folders
            .remove(old_name)
            .ok_or_else(|| anyhow::anyhow!("folder '{}' not found", old_name))?;

        // Update all sessions that reference this folder.
        for session_id in &folder.session_ids {
            if let Some(session) = self.sessions.get_mut(session_id) {
                session.folder = Some(new_name.to_string());
            }
        }

        folder.name = new_name.to_string();
        self.folders.insert(new_name.to_string(), folder);
        Ok(())
    }

    /// Delete a folder. The folder must be empty (no sessions).
    pub fn delete_folder(&mut self, name: &str) -> Result<()> {
        log::debug!("session: delete_folder name={:?}", name);
        let folder = self
            .folders
            .get(name)
            .ok_or_else(|| anyhow::anyhow!("folder '{}' not found", name))?;

        if !folder.session_ids.is_empty() {
            bail!(
                "folder '{}' is not empty (contains {} sessions)",
                name,
                folder.session_ids.len()
            );
        }

        self.folders.remove(name);
        Ok(())
    }

    /// Delete a folder and all sessions it contains (cascade).
    ///
    /// Returns a list of `(session_name, pane_ids)` for each deleted session
    /// so callers can clean up PTYs and notify clients.
    pub fn delete_folder_cascade(&mut self, name: &str) -> Result<Vec<(String, Vec<PaneId>)>> {
        log::debug!("session: delete_folder_cascade name={:?}", name);
        let folder = self
            .folders
            .remove(name)
            .ok_or_else(|| anyhow::anyhow!("folder '{}' not found", name))?;

        let mut deleted_sessions = Vec::new();
        for session_id in &folder.session_ids {
            if let Some(session) = self.sessions.remove(session_id) {
                // Every tab's popup too, for the reason `delete_session` gives.
                let mut pane_ids = Vec::new();
                for tab in &session.tabs {
                    pane_ids.extend(layout::all_pane_ids(&tab.layout));
                    pane_ids.extend(tab.popup_pane);
                }
                deleted_sessions.push((session_id.clone(), pane_ids));
            }
        }

        Ok(deleted_sessions)
    }

    /// List all folders with summary information.
    pub fn list_folders(&self) -> Vec<FolderInfo> {
        let mut infos: Vec<FolderInfo> = self
            .folders
            .values()
            .map(|f| FolderInfo {
                name: f.name.clone(),
                session_count: f.session_ids.len(),
            })
            .collect();
        infos.sort_by(|a, b| a.name.cmp(&b.name));
        infos
    }

    // -----------------------------------------------------------------------
    // Tab CRUD
    // -----------------------------------------------------------------------

    /// Create a new tab in the given session. Returns the initial pane ID.
    pub fn create_tab(
        &mut self,
        session: &str,
        name: &str,
        layout_mode: LayoutMode,
    ) -> Result<PaneId> {
        log::debug!("session: create_tab name={:?}, session={:?}", name, session);
        let pane_id = self.next_pane_id();
        let tab_id = self.next_tab_id();

        let sess = self
            .sessions
            .get_mut(session)
            .ok_or_else(|| anyhow::anyhow!("session '{}' not found", session))?;

        let tab = Tab::with_pane(tab_id, name, pane_id, layout_mode);

        sess.tabs.push(tab);
        sess.active_tab = sess.tabs.len() - 1;
        Ok(pane_id)
    }

    /// Decide whether [`ServerState::move_pane_to_tab`] would move `pane` as
    /// `request` asks, without changing anything. The daemon asks this before it
    /// returns a scrolled client to the live tail, so a refused move does not
    /// cost that client its scroll position.
    pub fn check_move_pane_to_tab(
        &self,
        session: &str,
        pane: PaneId,
        request: &MoveRequest,
    ) -> std::result::Result<(), MoveRefused> {
        self.plan_move(session, pane, request).map(|_| ())
    }

    fn plan_move(
        &self,
        session: &str,
        pane: PaneId,
        request: &MoveRequest,
    ) -> std::result::Result<MovePlan, MoveRefused> {
        let sess = self.sessions.get(session).ok_or(MoveRefused::NoSession)?;
        if sess.visible_popup().is_some() {
            return Err(MoveRefused::PopupVisible);
        }
        if sess.tabs.iter().any(|t| t.popup_pane == Some(pane)) {
            return Err(MoveRefused::PaneNotInAnyTab);
        }
        let source_idx = sess
            .tabs
            .iter()
            .position(|t| t.pane_order.contains(&pane))
            .ok_or(MoveRefused::PaneNotInAnyTab)?;
        if let Some(named) = &request.session {
            if !self.sessions.contains_key(named) {
                return Err(MoveRefused::NoSession);
            }
        }
        let (target_session, target_idx) = match request.target {
            MoveTarget::Tab(id) => {
                let (owner, owner_sess, target_idx) = self
                    .sessions
                    .iter()
                    .find_map(|(name, s)| {
                        s.tabs
                            .iter()
                            .position(|t| t.id == id)
                            .map(|idx| (name, s, idx))
                    })
                    .ok_or(MoveRefused::TargetNotFound)?;
                if request.session.as_ref().is_some_and(|named| named != owner) {
                    return Err(MoveRefused::TargetSessionMismatch);
                }
                if owner == session && target_idx == source_idx {
                    return Err(MoveRefused::TargetIsSourceTab);
                }
                if !owner_sess.tabs[target_idx].can_place_auto() {
                    return Err(MoveRefused::TargetLayoutMissingFocus);
                }
                (owner.clone(), Some(target_idx))
            }
            MoveTarget::NewTab => {
                let owner = request
                    .session
                    .clone()
                    .unwrap_or_else(|| session.to_owned());
                if owner == session
                    && sess.tabs.len() == 1
                    && sess.tabs[source_idx].pane_order.len() == 1
                {
                    return Err(MoveRefused::SolePaneInSoleTab);
                }
                (owner, None)
            }
        };
        Ok(MovePlan {
            source_idx,
            target_session,
            target_idx,
        })
    }

    /// Move a live pane out of its tab and into the requested tab, keeping its
    /// id, and make the target its session's active tab with the pane focused.
    /// The target may be in another session.
    ///
    /// Only the layout bookkeeping changes: the caller owns the PTY, which is
    /// never touched. An emptied source tab is removed, and so is a source
    /// session left with no tabs. Every refusal is decided before the first
    /// mutation, so a refused move leaves every session exactly as it was.
    pub fn move_pane_to_tab(
        &mut self,
        session: &str,
        pane: PaneId,
        request: impl Into<MoveRequest>,
        new_tab_layout: LayoutMode,
    ) -> std::result::Result<MoveOutcome, MoveRefused> {
        let request = request.into();
        let MovePlan {
            source_idx,
            target_session,
            target_idx,
        } = self.plan_move(session, pane, &request)?;
        let same_session = target_session == session;
        // Counted before the source tab goes, so a same-session move never
        // names its new tab after a tab that still exists.
        let new_tab_name = format!(
            "Tab {}",
            self.sessions
                .get(&target_session)
                .ok_or(MoveRefused::NoSession)?
                .tabs
                .len()
                + 1
        );
        let destination = match target_idx {
            Some(idx) => Destination::Existing(idx),
            None => Destination::New(self.next_tab_id()),
        };

        let source_sess = self
            .sessions
            .get_mut(session)
            .ok_or(MoveRefused::NoSession)?;
        let mut source_tab_popup = None;
        let source = &mut source_sess.tabs[source_idx];
        let name = layout::get_pane_name(&source.layout, pane).unwrap_or_default();
        let custom_name = layout::get_pane_custom_name(&source.layout, pane).flatten();
        let survivor = source.detach_pane(pane);
        match survivor {
            Some(survivor) => {
                if source.focused_pane == pane {
                    source.focus_pane(survivor);
                }
                source.rebuild_if_automatic();
            }
            None => {
                source_tab_popup = source_sess.tabs.remove(source_idx).take_popup();
            }
        }
        // A same-session move overwrites `active_tab` with the target below.
        // Another session's move leaves the source's `active_tab` as it was,
        // which is out of range or one tab off when the source tab was removed.
        let source_removed = if same_session {
            None
        } else if source_sess.tabs.is_empty() {
            let mut reap = self.remove_emptied_session(session);
            reap.extend(source_tab_popup.take());
            Some(reap)
        } else {
            if survivor.is_none() {
                source_sess.after_tab_removed(source_idx);
            }
            debug_check_invariant(source_sess, "move_pane_to_tab source");
            None
        };

        let sess = self
            .sessions
            .get_mut(&target_session)
            .ok_or(MoveRefused::NoSession)?;
        let target_idx = match destination {
            Destination::Existing(target_idx) => {
                let idx = if same_session && survivor.is_none() && source_idx < target_idx {
                    target_idx - 1
                } else {
                    target_idx
                };
                let tab = &mut sess.tabs[idx];
                tab.pane_order.push(pane);
                tab.place_auto(pane);
                tab.focus_new_pane(pane);
                idx
            }
            Destination::New(id) => {
                sess.tabs
                    .push(Tab::with_pane(id, &new_tab_name, pane, new_tab_layout));
                sess.tabs.len() - 1
            }
        };

        let tab = &mut sess.tabs[target_idx];
        layout::set_pane_name(&mut tab.layout, pane, &name);
        if let Some(custom_name) = custom_name {
            layout::set_pane_custom_name(&mut tab.layout, pane, &custom_name);
        }
        tab.activity = TabActivity::None;
        tab.last_output = None;
        sess.active_tab = target_idx;
        debug_check_invariant(sess, "move_pane_to_tab");
        Ok(MoveOutcome {
            target_session,
            target_idx,
            source_removed,
            source_tab_popup,
        })
    }

    /// Decide whether [`ServerState::move_tab_to_session`] would move the tab,
    /// without changing anything, and where the tab sits in `from`.
    pub fn check_move_tab_to_session(
        &self,
        tab_id: TabId,
        from: &str,
        to: &str,
    ) -> std::result::Result<usize, MoveRefused> {
        let source = self.sessions.get(from).ok_or(MoveRefused::NoSession)?;
        if !self.sessions.contains_key(to) {
            return Err(MoveRefused::NoSession);
        }
        if from == to {
            return Err(MoveRefused::TargetIsSourceSession);
        }
        let Some(index) = source.tabs.iter().position(|t| t.id == tab_id) else {
            let elsewhere = self
                .sessions
                .values()
                .any(|s| s.tabs.iter().any(|t| t.id == tab_id));
            return Err(if elsewhere {
                MoveRefused::TargetSessionMismatch
            } else {
                MoveRefused::TargetNotFound
            });
        };
        // While a popup is up the user works in it, and it moves with its tab.
        if index == source.active_tab && source.visible_popup().is_some() {
            return Err(MoveRefused::PopupVisible);
        }
        Ok(index)
    }

    /// Move a tab from one session to another, keeping its id, its layout and
    /// its panes. `activate` makes it the target's active tab; otherwise the
    /// target keeps showing what it showed.
    ///
    /// Only the bookkeeping changes: the caller owns the PTYs. A source left
    /// with no tabs is removed. Every refusal is decided before the first
    /// mutation, so a refused move leaves every session exactly as it was.
    pub fn move_tab_to_session(
        &mut self,
        tab_id: TabId,
        from: &str,
        to: &str,
        activate: bool,
    ) -> std::result::Result<TabMoveOutcome, MoveRefused> {
        let index = self.check_move_tab_to_session(tab_id, from, to)?;
        let source = self.sessions.get_mut(from).ok_or(MoveRefused::NoSession)?;
        let tab = source.tabs.remove(index);
        let mut panes = tab.pane_order.clone();
        panes.extend(tab.popup_pane);
        let source_removed = source.tabs.is_empty();
        if source_removed {
            self.remove_emptied_session(from);
        } else {
            source.after_tab_removed(index);
            debug_check_invariant(source, "move_tab_to_session source");
        }
        let target = self.sessions.get_mut(to).ok_or(MoveRefused::NoSession)?;
        target.tabs.push(tab);
        if activate {
            target.active_tab = target.tabs.len() - 1;
            let tab = &mut target.tabs[target.active_tab];
            tab.activity = TabActivity::None;
            tab.last_output = None;
        }
        debug_check_invariant(target, "move_tab_to_session");
        Ok(TabMoveOutcome {
            panes,
            source_removed,
        })
    }

    /// Remove a session whose last tab is gone, and its folder entry. Returns
    /// the popup panes of its remaining tabs for the caller to reap.
    pub(crate) fn remove_emptied_session(&mut self, name: &str) -> Vec<PaneId> {
        let Some(mut sess) = self.sessions.remove(name) else {
            return Vec::new();
        };
        if let Some(fid) = &sess.folder {
            if let Some(folder) = self.folders.get_mut(fid) {
                folder.session_ids.retain(|s| s != name);
            }
        }
        // A popup lives outside every layout tree, so the session going
        // away is the only thing that reclaims its PTY.
        sess.tabs.iter_mut().filter_map(Tab::take_popup).collect()
    }

    /// Close a tab by index. Returns the pane IDs that need cleanup and
    /// whether the session was deleted (if it was the last tab).
    pub fn close_tab(&mut self, session: &str, tab_idx: usize) -> Result<(Vec<PaneId>, bool)> {
        log::debug!(
            "session: close_tab index={}, session={:?}",
            tab_idx,
            session
        );
        let sess = self
            .sessions
            .get_mut(session)
            .ok_or_else(|| anyhow::anyhow!("session '{}' not found", session))?;

        if tab_idx >= sess.tabs.len() {
            bail!(
                "tab index {} out of range (session has {} tabs)",
                tab_idx,
                sess.tabs.len()
            );
        }

        let mut tab = sess.tabs.remove(tab_idx);
        let mut pane_ids = layout::all_pane_ids(&tab.layout);
        pane_ids.extend(tab.take_popup());

        if sess.tabs.is_empty() {
            pane_ids.extend(self.remove_emptied_session(session));
            return Ok((pane_ids, true));
        }

        sess.after_tab_removed(tab_idx);
        Ok((pane_ids, false))
    }

    /// Rename a tab by index.
    pub fn rename_tab(&mut self, session: &str, tab_idx: usize, new_name: &str) -> Result<()> {
        log::debug!(
            "session: rename_tab index={}, new_name={:?}, session={:?}",
            tab_idx,
            new_name,
            session
        );
        let sess = self
            .sessions
            .get_mut(session)
            .ok_or_else(|| anyhow::anyhow!("session '{}' not found", session))?;

        let tab = sess
            .tabs
            .get_mut(tab_idx)
            .ok_or_else(|| anyhow::anyhow!("tab index {} out of range", tab_idx))?;

        tab.name = new_name.to_string();
        Ok(())
    }

    /// Move a tab (identified by `tab_idx`) left/right by `delta` positions
    /// within its session's tab vector.
    ///
    /// The destination index is clamped to `[0, len - 1]`, so out-of-range
    /// deltas saturate at the ends rather than erroring. `active_tab` is
    /// preserved to keep pointing at the *same* tab it did before the move
    /// (tracked by tab id), regardless of whether the moved tab was the active
    /// one. A no-op move (destination == source) returns `Ok(())` unchanged.
    pub fn move_tab(&mut self, session: &str, tab_idx: usize, delta: i32) -> Result<()> {
        log::debug!(
            "session: move_tab index={}, delta={}, session={:?}",
            tab_idx,
            delta,
            session
        );
        let sess = self
            .sessions
            .get_mut(session)
            .ok_or_else(|| anyhow::anyhow!("session '{}' not found", session))?;

        let len = sess.tabs.len();
        if tab_idx >= len {
            bail!(
                "tab index {} out of range (session has {} tabs)",
                tab_idx,
                len
            );
        }

        // Clamp the destination to the valid range so large deltas saturate.
        let dest = (tab_idx as i32 + delta).clamp(0, len as i32 - 1) as usize;
        if dest == tab_idx {
            return Ok(());
        }

        // Remember which tab is active by identity so we can restore the index
        // after the reorder (the active tab may or may not be the moved one).
        let active_id = sess.tabs.get(sess.active_tab).map(|t| t.id);

        let tab = sess.tabs.remove(tab_idx);
        sess.tabs.insert(dest, tab);

        if let Some(active_id) = active_id {
            if let Some(pos) = sess.tabs.iter().position(|t| t.id == active_id) {
                sess.active_tab = pos;
            }
        }

        Ok(())
    }

    /// Navigate to a tab by index.
    pub fn goto_tab(&mut self, session: &str, tab_idx: usize) -> Result<()> {
        log::debug!("session: goto_tab index={}, session={:?}", tab_idx, session);
        let sess = self
            .sessions
            .get_mut(session)
            .ok_or_else(|| anyhow::anyhow!("session '{}' not found", session))?;

        if tab_idx >= sess.tabs.len() {
            bail!(
                "tab index {} out of range (session has {} tabs)",
                tab_idx,
                sess.tabs.len()
            );
        }

        sess.active_tab = tab_idx;
        // Clear activity for the newly-focused tab: it is now being viewed.
        if let Some(tab) = sess.tabs.get_mut(tab_idx) {
            tab.activity = TabActivity::None;
            tab.last_output = None;
        }
        Ok(())
    }

    /// The session that holds `pane` now, counting its popup. A pane can move
    /// to another session, so a session name captured when the pane was
    /// spawned stops being true; ask this instead.
    pub fn session_of_pane(&self, pane: PaneId) -> Option<&str> {
        self.sessions
            .values()
            .find(|s| {
                s.tabs
                    .iter()
                    .any(|t| t.popup_pane == Some(pane) || t.pane_order.contains(&pane))
            })
            .map(|s| s.name.as_str())
    }

    /// Record background output for the tab that owns `pane_id`.
    ///
    /// If the owning tab is its session's `active_tab` (foreground / being
    /// viewed), this is a no-op — the foreground tab never accrues activity.
    /// Otherwise the tab's state is updated: `Bell` if `bell` is set (Bell wins
    /// and is never downgraded to `Activity`), else `Activity`. `last_output`
    /// is refreshed to `now` so the silence timer restarts on every new byte.
    pub fn record_pane_activity(&mut self, pane_id: PaneId, bell: bool, now: Instant) {
        for sess in self.sessions.values_mut() {
            let active = sess.active_tab;
            for (idx, tab) in sess.tabs.iter_mut().enumerate() {
                if layout::all_pane_ids(&tab.layout).contains(&pane_id) {
                    if idx == active {
                        // Foreground tab: being viewed, never accrues activity.
                        return;
                    }
                    if bell {
                        tab.activity = TabActivity::Bell;
                    } else if tab.activity != TabActivity::Bell {
                        // Don't downgrade a pending Bell to Activity. New output
                        // also revives a Silent tab back to Activity.
                        tab.activity = TabActivity::Activity;
                    }
                    tab.last_output = Some(now);
                    return;
                }
            }
        }
    }

    /// Whether `pane_id` is some tab's popup, which is in no tab's layout.
    pub fn is_popup(&self, pane_id: PaneId) -> bool {
        self.sessions
            .values()
            .flat_map(|sess| &sess.tabs)
            .any(|tab| tab.popup_pane == Some(pane_id))
    }

    /// The session and tab index that own `pane_id`, by [`Tab::panes`]. A
    /// popup is in no tab's [`Tab::panes`], so it is `None` like an unknown id.
    pub fn locate_pane(&self, pane_id: PaneId) -> Option<(SessionId, usize)> {
        self.sessions.iter().find_map(|(name, sess)| {
            sess.tabs
                .iter()
                .position(|tab| tab.panes().contains(&pane_id))
                .map(|idx| (name.clone(), idx))
        })
    }

    /// Promote any background tab that has been quietly in `Activity` past the
    /// `threshold` to `Silent` ("finished"). Returns the names of sessions that
    /// had at least one tab change, so the caller can re-render only those.
    ///
    /// `Bell` tabs are left untouched. `now` is injected for deterministic
    /// testing (see [`should_promote_to_silent`]).
    pub fn promote_silent_tabs(&mut self, now: Instant, threshold: Duration) -> Vec<String> {
        let mut affected = Vec::new();
        for (name, sess) in self.sessions.iter_mut() {
            let mut changed = false;
            for tab in sess.tabs.iter_mut() {
                if should_promote_to_silent(tab.activity, tab.last_output, now, threshold) {
                    tab.activity = TabActivity::Silent;
                    changed = true;
                }
            }
            if changed {
                affected.push(name.clone());
            }
        }
        affected
    }

    /// Clear activity on a session's currently-active tab. Used on attach/focus
    /// so a freshly-viewed tab never shows a stale marker.
    pub fn clear_active_tab_activity(&mut self, session: &str) {
        if let Some(sess) = self.sessions.get_mut(session) {
            let active = sess.active_tab;
            if let Some(tab) = sess.tabs.get_mut(active) {
                tab.activity = TabActivity::None;
                tab.last_output = None;
            }
        }
    }

    // -----------------------------------------------------------------------
    // Session movement
    // -----------------------------------------------------------------------

    // -----------------------------------------------------------------------
    // Session tree (for session manager)
    // -----------------------------------------------------------------------

    /// Build the full session tree hierarchy.
    ///
    /// Returns `(folders, unfiled)` where `folders` contains sessions grouped
    /// by folder, and `unfiled` contains sessions not in any folder.
    ///
    /// `current_session` marks which session the requesting client is attached
    /// to. `client_counts` maps session name to the number of clients attached.
    /// `pane_names` maps pane IDs to display names (e.g. process name).
    /// `pane_cwds` maps pane IDs to working directories; only the panes that end
    /// up carrying a [`PaneTreeEntry::cwd`] are looked up in it, so the caller
    /// need only resolve those (see [`send_session_tree_to`]).
    ///
    /// [`send_session_tree_to`]: crate::server::daemon
    pub fn build_session_tree(
        &self,
        current_session: Option<&str>,
        client_counts: &HashMap<String, usize>,
        pane_names: &HashMap<PaneId, String>,
        pane_cwds: &HashMap<PaneId, String>,
    ) -> (Vec<FolderTreeEntry>, Vec<SessionTreeEntry>) {
        let build_entry = |session: &Session| -> SessionTreeEntry {
            let tabs = session
                .tabs
                .iter()
                .enumerate()
                .map(|(ti, tab)| {
                    let is_active = ti == session.active_tab;
                    let panes = layout::all_pane_ids(&tab.layout)
                        .into_iter()
                        .map(|pid| PaneTreeEntry {
                            id: pid,
                            name: pane_names
                                .get(&pid)
                                .cloned()
                                .unwrap_or_else(|| format!("pane-{}", pid)),
                            is_focused: pid == tab.focused_pane,
                            // Only THE focused pane -- the active tab's -- gets a
                            // cwd. Every tab marks its own `focused_pane`, so
                            // filling them all would hand a consumer several
                            // equally-focused directories and no way to choose.
                            cwd: if is_active && pid == tab.focused_pane {
                                pane_cwds.get(&pid).cloned()
                            } else {
                                None
                            },
                        })
                        .collect();
                    TabTreeEntry {
                        id: tab.id,
                        name: tab.name.clone(),
                        panes,
                        is_active,
                    }
                })
                .collect();
            SessionTreeEntry {
                name: session.name.clone(),
                tabs,
                client_count: client_counts.get(&session.name).copied().unwrap_or(0),
                is_current: current_session == Some(&session.name),
            }
        };

        let mut folders = Vec::new();
        for folder in self.folders.values() {
            let mut sessions = Vec::new();
            let mut seen = HashSet::new();
            for session_id in &folder.session_ids {
                if !seen.insert(session_id.clone()) {
                    continue; // skip duplicates
                }
                if let Some(session) = self.sessions.get(session_id) {
                    sessions.push(build_entry(session));
                }
            }
            sessions.sort_by(|a, b| a.name.cmp(&b.name));
            folders.push(FolderTreeEntry {
                name: folder.name.clone(),
                sessions,
            });
        }
        folders.sort_by(|a, b| a.name.cmp(&b.name));

        // A session whose folder does not list it is in no folder entry. It is
        // listed unfiled, so that no tree ever omits a live session: a client
        // verifying a restored View cell reads a pane missing from the tree as
        // gone and deletes the cell.
        let filed: HashSet<&str> = self
            .folders
            .values()
            .flat_map(|f| f.session_ids.iter())
            .filter(|id| self.sessions.contains_key(*id))
            .map(String::as_str)
            .collect();
        let mut unfiled = Vec::new();
        for session in self.sessions.values() {
            if session.folder.is_none() || !filed.contains(session.name.as_str()) {
                unfiled.push(build_entry(session));
            }
        }
        unfiled.sort_by(|a, b| a.name.cmp(&b.name));

        (folders, unfiled)
    }

    // -----------------------------------------------------------------------
    // Session movement
    // -----------------------------------------------------------------------

    /// Move a session to a different folder (or to top-level if `None`).
    pub fn move_session(&mut self, session_name: &str, target_folder: Option<&str>) -> Result<()> {
        log::debug!(
            "session: move_session name={:?}, target_folder={:?}",
            session_name,
            target_folder
        );
        let sess = self
            .sessions
            .get_mut(session_name)
            .ok_or_else(|| anyhow::anyhow!("session '{}' not found", session_name))?;

        let old_folder = sess.folder.clone();

        // Remove from old folder.
        if let Some(ref old_fid) = old_folder {
            if let Some(folder) = self.folders.get_mut(old_fid) {
                folder.session_ids.retain(|s| s != session_name);
            }
        }

        // Add to new folder.
        match target_folder {
            Some(folder_name) => {
                // Create folder if it doesn't exist.
                if !self.folders.contains_key(folder_name) {
                    self.folders.insert(
                        folder_name.to_string(),
                        Folder {
                            name: folder_name.to_string(),
                            session_ids: Vec::new(),
                        },
                    );
                }
                let folder = self
                    .folders
                    .get_mut(folder_name)
                    .expect("folder was just created or already exists");
                if !folder.session_ids.contains(&session_name.to_string()) {
                    folder.session_ids.push(session_name.to_string());
                }

                // Re-borrow session mutably.
                let sess = self.sessions.get_mut(session_name).expect("session exists");
                sess.folder = Some(folder_name.to_string());
            }
            None => {
                let sess = self.sessions.get_mut(session_name).expect("session exists");
                sess.folder = None;
            }
        }

        Ok(())
    }
}

impl Default for ServerState {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_new_server_state() {
        let state = ServerState::new();
        assert!(state.sessions.is_empty());
        assert!(state.folders.is_empty());
    }

    // -- Shared view registry (Phase 2: logic moved here from the client) -----

    fn reload(st: &ServerState) -> ServerState {
        let mut loaded: ServerState =
            serde_json::from_str(&serde_json::to_string(st).unwrap()).unwrap();
        loaded.ensure_id_counters();
        loaded
    }

    #[test]
    fn views_survive_a_serde_round_trip() {
        let mut st = ServerState::new();
        let id = st.view_create("V".into(), &EnabledLayouts::default());
        st.view_add_cells(
            id,
            vec![
                (ConnDescriptor::Local, 4),
                (ConnDescriptor::Remote("mini".into()), 9),
            ],
            &HashMap::new(),
        );
        st.view_set_focus(id, st.views[0].cells[1].id);
        st.view_cycle_layout(id, &EnabledLayouts::default());
        let loaded = reload(&st);
        assert_eq!(loaded.views.len(), 1);
        let (a, b) = (&st.views[0], &loaded.views[0]);
        assert_eq!((a.id, &a.name, a.focused), (b.id, &b.name, b.focused));
        assert_eq!(a.layout_name(), b.layout_name());
        let cells = |v: &ServerView| {
            v.cells
                .iter()
                .map(|c| (c.id, c.conn.clone(), c.pane_id))
                .collect::<Vec<_>>()
        };
        assert_eq!(cells(a), cells(b));
    }

    #[test]
    fn a_loaded_registry_never_reissues_a_view_or_cell_id() {
        let mut st = ServerState::new();
        let id = st.view_create("V".into(), &EnabledLayouts::default());
        st.view_add_cells(
            id,
            vec![(ConnDescriptor::Local, 1), (ConnDescriptor::Local, 2)],
            &HashMap::new(),
        );
        let mut json: serde_json::Value = serde_json::to_value(&st).unwrap();
        json["next_view_id"] = 0.into();
        json["views"][0]["next_cell_id"] = 0.into();
        let mut loaded: ServerState = serde_json::from_value(json).unwrap();
        loaded.ensure_id_counters();
        let fresh = loaded.view_create("W".into(), &EnabledLayouts::default());
        assert!(fresh > id);
        loaded.view_add_cells(id, vec![(ConnDescriptor::Local, 3)], &HashMap::new());
        let ids: Vec<CellId> = loaded.views[0].cells.iter().map(|c| c.id).collect();
        assert!(ids[2] > ids[0].max(ids[1]), "{ids:?}");
    }

    #[test]
    fn a_state_with_no_views_key_loads_an_empty_registry() {
        let mut json: serde_json::Value = serde_json::to_value(ServerState::new()).unwrap();
        let obj = json.as_object_mut().unwrap();
        obj.remove("views");
        obj.remove("next_view_id");
        let mut loaded: ServerState = serde_json::from_value(json).unwrap();
        loaded.ensure_id_counters();
        assert!(loaded.views.is_empty());
        assert_eq!(
            loaded.view_create("V".into(), &EnabledLayouts::default()),
            1
        );
    }

    fn view_of(panes: &[PaneId]) -> ServerState {
        let mut st = ServerState::new();
        let id = st.view_create("V".into(), &EnabledLayouts::default());
        st.view_add_cells(
            id,
            panes.iter().map(|&p| (ConnDescriptor::Local, p)).collect(),
            &HashMap::new(),
        );
        st
    }

    fn set(ids: &[PaneId]) -> HashSet<PaneId> {
        ids.iter().copied().collect()
    }

    fn pane_ids_of(v: &ServerView) -> Vec<PaneId> {
        v.cells.iter().map(|c| c.pane_id).collect()
    }

    #[test]
    fn a_prune_keeps_focus_on_the_cell_it_was_on() {
        for (focused, dead, want_focus_pane) in [(2, 1, 3), (0, 2, 1), (1, 3, 2)] {
            let mut st = view_of(&[1, 2, 3]);
            st.views[0].focused = focused;
            st.prune_restored_views(&(&set(&[1, 2, 3]) - &set(&[dead])), &set(&[]));
            let v = &st.views[0];
            assert_eq!(v.cells.len(), 2);
            assert!(v.focused < 2);
            assert_eq!(v.cells[v.focused].pane_id, want_focus_pane, "dead {dead}");
        }
    }

    #[test]
    fn a_prune_that_drops_the_focused_cell_clamps_focus() {
        let mut st = view_of(&[1, 2, 3]);
        st.views[0].focused = 2;
        st.prune_restored_views(&set(&[1, 2]), &set(&[]));
        assert_eq!(st.views[0].focused, 1);
    }

    #[test]
    fn a_prune_drops_the_cell_from_the_custom_tree() {
        use super::super::layout::all_pane_ids;
        let mut st = view_of(&[1, 2, 3]);
        let tree = st.views[0].auto_tree();
        st.views[0].custom_tree = Some(tree);
        let keep: Vec<CellId> = vec![st.views[0].cells[0].id, st.views[0].cells[2].id];
        st.prune_restored_views(&set(&[1, 3]), &set(&[]));
        let mut ids = all_pane_ids(st.views[0].custom_tree.as_ref().unwrap());
        ids.sort();
        assert_eq!(ids, keep);
    }

    #[test]
    fn a_prune_ends_a_float_only_on_the_dropped_focused_cell() {
        for (mode, focused, dead, want) in [
            (ZoomMode::Float, 1, 2, None),
            (ZoomMode::Float, 0, 2, Some(ZoomMode::Float)),
            (ZoomMode::Fullscreen, 1, 2, Some(ZoomMode::Fullscreen)),
            (ZoomMode::Fullscreen, 0, 2, Some(ZoomMode::Fullscreen)),
        ] {
            let mut st = view_of(&[1, 2, 3]);
            st.views[0].focused = focused;
            st.views[0].zoom = Some(mode);
            st.prune_restored_views(&(&set(&[1, 2, 3]) - &set(&[dead])), &set(&[]));
            assert_eq!(st.views[0].zoom, want, "{mode:?} focused {focused}");
        }
    }

    #[test]
    fn a_prune_deletes_a_view_with_no_cell_left_and_one_saved_empty() {
        let mut st = view_of(&[1, 2]);
        st.view_create("empty".into(), &EnabledLayouts::default());
        let keep = st.view_create("keep".into(), &EnabledLayouts::default());
        st.view_add_cells(keep, vec![(ConnDescriptor::Local, 5)], &HashMap::new());
        let report = st.prune_restored_views(&set(&[5]), &set(&[]));
        assert_eq!(
            st.views.iter().map(|v| v.id).collect::<Vec<_>>(),
            vec![keep]
        );
        assert_eq!(report.dropped_views, vec![1, 2]);
        assert_eq!(report.dropped_cells, 2);
        assert!(report.changed());
    }

    #[test]
    fn a_prune_keeps_dormant_and_remote_cells() {
        let mut st = view_of(&[1, 2]);
        let id = st.views[0].id;
        st.view_add_cells(
            id,
            vec![(ConnDescriptor::Remote("mini".into()), 2)],
            &HashMap::new(),
        );
        let report = st.prune_restored_views(&set(&[1]), &set(&[2]));
        assert_eq!(pane_ids_of(&st.views[0]), vec![1, 2, 2]);
        assert!(!report.changed());
        assert_eq!(report.unverified_cells, 1);
        let report = st.prune_restored_views(&set(&[]), &set(&[]));
        assert_eq!(st.views[0].cells.len(), 1);
        assert_eq!(
            st.views[0].cells[0].conn,
            ConnDescriptor::Remote("mini".into())
        );
        assert_eq!(report.pruned_views, vec![(id, 1, 3)]);
    }

    #[test]
    fn a_prune_marks_a_cell_on_a_dormant_pane_only() {
        let mut st = view_of(&[1, 2]);
        let id = st.views[0].id;
        st.view_add_cells(
            id,
            vec![(ConnDescriptor::Remote("mini".into()), 2)],
            &HashMap::new(),
        );
        let report = st.prune_restored_views(&set(&[1]), &set(&[2]));
        let pending: Vec<_> = st.views[0].cells.iter().map(|c| c.pending).collect();
        assert_eq!(
            pending,
            vec![
                None,
                Some(CellPending::Dormant),
                Some(CellPending::Unverified)
            ]
        );
        assert_eq!(report.dormant_cells, 1);
        assert_eq!(report.unverified_cells, 1);
    }

    /// A view with Local cells on panes 1 and 2 and Remote cells on `mini`
    /// panes 7, 8 and 9, as a restore leaves it: pane 2 dormant, every
    /// remote cell unverified. Returns the view id and the cell ids.
    fn restored_mixed_view() -> (ServerState, ViewId, Vec<CellId>) {
        let mut st = view_of(&[1, 2]);
        let id = st.views[0].id;
        let mini = || ConnDescriptor::Remote("mini".into());
        st.view_add_cells(
            id,
            vec![(mini(), 7), (mini(), 8), (mini(), 9)],
            &HashMap::new(),
        );
        st.prune_restored_views(&set(&[1]), &set(&[2]));
        let cells = st.views[0].cells.iter().map(|c| c.id).collect();
        (st, id, cells)
    }

    fn pending_of(st: &ServerState) -> Vec<Option<CellPending>> {
        st.views[0].cells.iter().map(|c| c.pending).collect()
    }

    #[test]
    fn a_verdict_resolves_each_pending_remote_cell_once() {
        let (mut st, id, c) = restored_mixed_view();
        let out = st.view_apply_verdict(id, &[c[2]], &[c[3]], &[c[4]]);
        assert_eq!(
            out,
            VerdictOutcome {
                live: 1,
                dormant: 1,
                gone: 1,
                view_dropped: false
            }
        );
        assert_eq!(
            pending_of(&st),
            vec![
                None,
                Some(CellPending::Dormant),
                None,
                Some(CellPending::Dormant)
            ]
        );
        assert!(!st
            .view_apply_verdict(id, &[c[2]], &[c[3]], &[c[4]])
            .changed());
    }

    #[test]
    fn a_verdict_never_touches_a_local_cell_or_a_resolved_one() {
        let (mut st, id, c) = restored_mixed_view();
        st.view_apply_verdict(id, &[c[2]], &[], &[]);
        let out = st.view_apply_verdict(id, &[c[0], c[1]], &[c[0]], &[c[0], c[1], c[2]]);
        assert!(!out.changed(), "{out:?}");
        assert_eq!(st.views[0].cells.len(), 5);
        assert_eq!(st.views[0].cells[1].pending, Some(CellPending::Dormant));
    }

    #[test]
    fn a_verdict_for_an_unknown_view_or_cell_changes_nothing() {
        let (mut st, id, _) = restored_mixed_view();
        assert!(!st.view_apply_verdict(id + 9, &[1], &[2], &[3]).changed());
        assert!(!st.view_apply_verdict(id, &[99], &[98], &[97]).changed());
        assert_eq!(st.views[0].cells.len(), 5);
    }

    #[test]
    fn a_dormant_remote_cell_can_still_go_live_or_gone() {
        let (mut st, id, c) = restored_mixed_view();
        st.view_apply_verdict(id, &[], &[c[2], c[3]], &[]);
        assert!(!st.view_apply_verdict(id, &[], &[c[2]], &[]).changed());
        assert_eq!(st.view_apply_verdict(id, &[c[2]], &[], &[c[3]]).gone, 1);
        assert_eq!(st.views[0].cells.len(), 4);
        assert_eq!(st.views[0].cells[2].pending, None);
    }

    #[test]
    fn a_gone_verdict_deletes_the_view_it_empties() {
        let mut st = ServerState::new();
        let id = st.view_create("R".into(), &EnabledLayouts::default());
        st.view_add_cells(
            id,
            vec![(ConnDescriptor::Remote("mini".into()), 3)],
            &HashMap::new(),
        );
        st.prune_restored_views(&set(&[]), &set(&[]));
        let cell = st.views[0].cells[0].id;
        let out = st.view_apply_verdict(id, &[], &[], &[cell]);
        assert!(out.view_dropped);
        assert!(st.views.is_empty());
    }

    #[test]
    fn waking_clears_only_the_resurrected_panes() {
        let mut st = view_of(&[1, 2, 3]);
        st.prune_restored_views(&set(&[]), &set(&[1, 2, 3]));
        assert!(st.view_wake_dormant_cells(&set(&[1, 3])));
        let pending: Vec<_> = st.views[0].cells.iter().map(|c| c.pending).collect();
        assert_eq!(pending, vec![None, Some(CellPending::Dormant), None]);
        assert!(!st.view_wake_dormant_cells(&set(&[1, 3])));
    }

    #[test]
    fn a_state_id_is_32_hex_characters_and_never_repeats() {
        let (a, b) = (new_state_id(), new_state_id());
        assert_eq!(a.len(), 32);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()), "{a}");
        assert_ne!(a, b);
    }

    #[test]
    fn a_remote_cell_keeps_its_origin_and_a_local_cell_has_none() {
        let mut st = ServerState::new();
        let id = st.view_create("V".into(), &EnabledLayouts::default());
        let ids: HashMap<String, String> = [("mini".to_string(), "abc".to_string())].into();
        st.view_add_cells(
            id,
            vec![
                (ConnDescriptor::Local, 1),
                (ConnDescriptor::Remote("mini".into()), 2),
                (ConnDescriptor::Remote("other".into()), 3),
            ],
            &ids,
        );
        st.state_id = Some("self".into());
        let loaded = reload(&st);
        let origins: Vec<_> = loaded.views[0]
            .cells
            .iter()
            .map(|c| c.origin.clone())
            .collect();
        assert_eq!(origins, vec![None, Some("abc".to_string()), None]);
        assert_eq!(loaded.state_id.as_deref(), Some("self"));
    }

    #[test]
    fn adopting_views_moves_the_state_id_too() {
        let mut dormant = ServerState::new();
        dormant.state_id = Some("kept".into());
        let mut live = ServerState::new();
        live.adopt_views_from(&mut dormant);
        assert_eq!(live.state_id.as_deref(), Some("kept"));
        assert_eq!(dormant.state_id, None);
    }

    #[test]
    fn a_pending_marker_is_never_saved() {
        let mut st = view_of(&[1]);
        st.prune_restored_views(&set(&[]), &set(&[1]));
        assert_eq!(st.views[0].cells[0].pending, Some(CellPending::Dormant));
        let json = serde_json::to_string(&st).unwrap();
        assert!(!json.contains("pending"), "{json}");
        assert_eq!(reload(&st).views[0].cells[0].pending, None);
    }

    #[test]
    fn a_view_mutator_reports_whether_it_changed_anything() {
        let mut st = view_of(&[1, 2]);
        let id = st.views[0].id;
        let (c0, c1) = (st.views[0].cells[0].id, st.views[0].cells[1].id);
        let none = HashMap::new();
        let unknown = id + 9;
        assert!(!st.view_delete(unknown));
        assert!(!st.view_rename(unknown, "x".into()));
        assert!(st.view_rename(id, "W".into()));
        assert!(!st.view_add_cells(unknown, vec![(ConnDescriptor::Local, 3)], &none));
        assert!(!st.view_add_cells(id, vec![], &none));
        assert!(!st.view_remove_cell(id, 99));
        assert!(!st.view_set_focus(id, c0));
        assert!(st.view_set_focus(id, c1));
        assert!(!st.view_set_focus(unknown, c0));
        assert!(!st.view_cycle_layout(unknown, &EnabledLayouts::default()));
        assert!(!st.view_set_master(unknown));
        assert!(!st.view_resize_cell(unknown, c0, FocusDirection::Left, 5));
        let area = Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        };
        assert!(!st.view_move_cell(unknown, c0, FocusDirection::Left, area));
        assert!(st.view_remove_cell(id, c0));
        assert!(st.view_delete(id));
    }

    fn columns_view(n: usize) -> (ServerState, ViewId) {
        let panes: Vec<PaneId> = (1..=n as PaneId).collect();
        let mut st = view_of(&panes);
        st.views[0].layout = LayoutMode::Columns(layout::ColumnsLayout);
        let id = st.views[0].id;
        (st, id)
    }

    /// The cells under each child of the split at `path`, as the view's tree
    /// holds them now: what a client that read the latest `ViewList` sends.
    fn sides_now(st: &ServerState, id: ViewId, path: &[bool]) -> (Vec<CellId>, Vec<CellId>) {
        let Some(v) = st.views.iter().find(|v| v.id == id) else {
            return Default::default();
        };
        let tree = v.custom_tree.clone().unwrap_or_else(|| v.auto_tree());
        match layout::node_at(&tree, path) {
            Some(LayoutNode::Split { first, second, .. }) => {
                (layout::all_pane_ids(first), layout::all_pane_ids(second))
            }
            _ => Default::default(),
        }
    }

    fn set_ratio(
        st: &mut ServerState,
        id: ViewId,
        path: &[bool],
        direction: Direction,
        ratio: f32,
    ) -> bool {
        let (first, second) = sides_now(st, id, path);
        st.view_set_split_ratio(id, path, direction, (&first, &second), ratio)
    }

    #[test]
    fn a_split_ratio_is_refused_when_the_split_holds_other_cells() {
        let (mut st, id) = columns_view(3);
        let ids: Vec<CellId> = st.views[0].cells.iter().map(|c| c.id).collect();
        let stale = (vec![ids[0]], vec![ids[1], ids[2]]);
        assert!(!st.view_set_split_ratio(id, &[], Direction::Vertical, (&stale.1, &stale.0), 0.4));
        assert!(!st.view_set_split_ratio(
            id,
            &[],
            Direction::Vertical,
            (&stale.0, &stale.1[..1]),
            0.4
        ));
        assert!(st.views[0].custom_tree.is_none());
        let reordered = (vec![ids[0]], vec![ids[2], ids[1]]);
        assert!(st.view_set_split_ratio(
            id,
            &[],
            Direction::Vertical,
            (&reordered.0, &reordered.1),
            0.4
        ));
        st.view_remove_cell(id, ids[0]);
        let tree = format!("{:?}", st.views[0].custom_tree);
        assert!(!st.view_set_split_ratio(id, &[], Direction::Vertical, (&stale.0, &stale.1), 0.6));
        assert_eq!(format!("{:?}", st.views[0].custom_tree), tree);
    }

    fn ratio_at(st: &ServerState, path: &[bool]) -> Option<f32> {
        layout::split_ratio(st.views[0].custom_tree.as_ref()?, path)
    }

    #[test]
    fn a_split_ratio_ejects_an_automatic_view_to_a_custom_tree() {
        let (mut st, id) = columns_view(2);
        assert!(st.views[0].custom_tree.is_none());
        assert!(set_ratio(&mut st, id, &[], Direction::Vertical, 0.3));
        assert_eq!(ratio_at(&st, &[]), Some(0.3));
        assert_eq!(st.views[0].layout_name(), "custom");
    }

    #[test]
    fn a_split_ratio_changes_the_addressed_split_of_a_custom_tree() {
        let (mut st, id) = columns_view(3);
        assert!(set_ratio(&mut st, id, &[], Direction::Vertical, 0.3));
        let root = ratio_at(&st, &[]);
        assert!(set_ratio(&mut st, id, &[true], Direction::Vertical, 0.7));
        assert_eq!(ratio_at(&st, &[true]), Some(0.7));
        assert_eq!(ratio_at(&st, &[]), root);
    }

    #[test]
    fn an_unchanged_split_ratio_is_a_no_op_and_keeps_the_view_automatic() {
        let (mut st, id) = columns_view(2);
        let current = layout::split_ratio(&st.views[0].auto_tree(), &[]).unwrap();
        assert!(!set_ratio(&mut st, id, &[], Direction::Vertical, current));
        assert!(st.views[0].custom_tree.is_none());
    }

    #[test]
    fn a_split_ratio_is_refused_without_a_matching_split() {
        let (mut st, id) = columns_view(2);
        assert!(!set_ratio(&mut st, id, &[], Direction::Horizontal, 0.3));
        assert!(!set_ratio(&mut st, id, &[false], Direction::Vertical, 0.3));
        assert!(!set_ratio(
            &mut st,
            id,
            &[true, true],
            Direction::Vertical,
            0.3
        ));
        assert!(!set_ratio(&mut st, id + 9, &[], Direction::Vertical, 0.3));
        assert!(!set_ratio(&mut st, id, &[], Direction::Vertical, f32::NAN));
        assert!(st.views[0].custom_tree.is_none());

        assert!(set_ratio(&mut st, id, &[], Direction::Vertical, 0.3));
        let tree = format!("{:?}", st.views[0].custom_tree);
        assert!(!set_ratio(&mut st, id, &[], Direction::Horizontal, 0.6));
        assert!(!set_ratio(&mut st, id, &[], Direction::Vertical, f32::NAN));
        assert_eq!(format!("{:?}", st.views[0].custom_tree), tree);
    }

    #[test]
    fn a_split_ratio_on_an_empty_view_is_refused() {
        let mut st = ServerState::new();
        let id = st.view_create("V".into(), &EnabledLayouts::default());
        assert!(!set_ratio(&mut st, id, &[], Direction::Vertical, 0.3));
    }

    #[test]
    fn a_split_ratio_is_clamped_to_the_ratio_bounds() {
        let (mut st, id) = columns_view(2);
        assert!(set_ratio(&mut st, id, &[], Direction::Vertical, 0.0));
        let low = ratio_at(&st, &[]).unwrap();
        assert!(set_ratio(&mut st, id, &[], Direction::Vertical, 1.0));
        let high = ratio_at(&st, &[]).unwrap();
        assert!((low - 0.1).abs() < f32::EPSILON, "{low}");
        assert!((high - 0.9).abs() < f32::EPSILON, "{high}");
        assert!(!set_ratio(&mut st, id, &[], Direction::Vertical, 5.0));
    }

    /// `ViewResizeCell` adjusts a cell's NEAREST ancestor, and the root of two
    /// column pairs is nobody's: this is the split only a path can address.
    #[test]
    fn the_middle_divider_of_four_columns_is_settable() {
        let (mut st, id) = columns_view(4);
        let leaf = |p: PaneId| Box::new(LayoutNode::new_stack(p));
        let half = |a: PaneId, b: PaneId| {
            Box::new(LayoutNode::Split {
                direction: Direction::Vertical,
                ratio: 0.5,
                first: leaf(a),
                second: leaf(b),
            })
        };
        let ids: Vec<CellId> = st.views[0].cells.iter().map(|c| c.id).collect();
        st.views[0].custom_tree = Some(LayoutNode::Split {
            direction: Direction::Vertical,
            ratio: 0.5,
            first: half(ids[0], ids[1]),
            second: half(ids[2], ids[3]),
        });
        let before = st.views[0].custom_tree.clone();
        for (cell, dir) in [
            (ids[1], FocusDirection::Right),
            (ids[2], FocusDirection::Left),
        ] {
            st.view_resize_cell(id, cell, dir, 10);
            assert_eq!(ratio_at(&st, &[]), Some(0.5), "cell {cell}");
            st.views[0].custom_tree = before.clone();
        }
        assert!(set_ratio(&mut st, id, &[], Direction::Vertical, 0.6));
        assert_eq!(ratio_at(&st, &[]), Some(0.6));
        assert_eq!(ratio_at(&st, &[false]), Some(0.5));
        assert_eq!(ratio_at(&st, &[true]), Some(0.5));
    }

    #[test]
    fn removing_the_last_cell_at_run_time_keeps_the_view() {
        let mut st = view_of(&[1]);
        let (id, cell) = (st.views[0].id, st.views[0].cells[0].id);
        st.view_remove_cell(id, cell);
        assert_eq!(st.views.len(), 1);
        assert!(st.views[0].cells.is_empty());
    }

    #[test]
    fn adopting_views_empties_the_source() {
        let mut dormant = ServerState::new();
        let id = dormant.view_create("V".into(), &EnabledLayouts::default());
        dormant.view_add_cells(id, vec![(ConnDescriptor::Local, 7)], &HashMap::new());
        let mut live = ServerState::new();
        live.adopt_views_from(&mut dormant);
        assert!(dormant.views.is_empty());
        assert_eq!(live.views.len(), 1);
        assert!(live.view_create("W".into(), &EnabledLayouts::default()) > id);
    }

    #[test]
    fn view_add_cells_assigns_ids_and_splices_custom_tree() {
        use super::super::layout::all_pane_ids;
        let mut st = ServerState::new();
        let id = st.view_create("V".into(), &EnabledLayouts::default());
        // Two cells, then seed a custom tree, then add a third: the new cell's
        // stable id is spliced into the manual arrangement (mirrors the old
        // client `add_cell` test that moved to the server).
        st.view_add_cells(
            id,
            vec![(ConnDescriptor::Local, 1), (ConnDescriptor::Local, 2)],
            &HashMap::new(),
        );
        {
            let v = st.find_view_mut(id).unwrap();
            v.custom_tree = Some(v.auto_tree());
        }
        let before = all_pane_ids(st.views[0].custom_tree.as_ref().unwrap()).len();
        st.view_add_cells(id, vec![(ConnDescriptor::Local, 3)], &HashMap::new());
        let v = &st.views[0];
        assert_eq!(v.cells.len(), 3);
        let new_id = v.cells[2].id;
        let ids = all_pane_ids(v.custom_tree.as_ref().unwrap());
        assert_eq!(ids.len(), before + 1);
        assert!(
            ids.contains(&new_id),
            "new cell id spliced into custom tree"
        );
    }

    #[test]
    fn view_remove_cell_prunes_tree_and_clamps_focus() {
        use super::super::layout::all_pane_ids;
        let mut st = ServerState::new();
        let id = st.view_create("V".into(), &EnabledLayouts::default());
        st.view_add_cells(
            id,
            vec![(ConnDescriptor::Local, 1), (ConnDescriptor::Local, 2)],
            &HashMap::new(),
        );
        let (c0, c1) = (st.views[0].cells[0].id, st.views[0].cells[1].id);
        {
            let v = st.find_view_mut(id).unwrap();
            v.custom_tree = Some(v.auto_tree());
            v.focused = 1;
        }
        st.view_remove_cell(id, c0);
        let v = &st.views[0];
        assert_eq!(v.cells.len(), 1);
        let ids = all_pane_ids(v.custom_tree.as_ref().unwrap());
        assert!(!ids.contains(&c0) && ids.contains(&c1));
        assert_eq!(v.focused, 0, "focus clamped after removal");
        // Removing the last cell clears the custom tree back to automatic.
        st.view_remove_cell(id, c1);
        assert!(st.views[0].cells.is_empty());
        assert!(st.views[0].custom_tree.is_none());
    }

    fn four_cell_grid_view() -> (ServerState, ViewId, Vec<CellId>) {
        let mut st = ServerState::new();
        let id = st.view_create("V".into(), &EnabledLayouts::default());
        st.view_add_cells(
            id,
            (1..=4).map(|p| (ConnDescriptor::Local, p)).collect(),
            &HashMap::new(),
        );
        st.view_set_layout(id, "grid", &EnabledLayouts::default())
            .expect("grid");
        let ids = st.views[0].cells.iter().map(|c| c.id).collect();
        (st, id, ids)
    }

    const VIEW_AREA: Rect = Rect {
        x: 0,
        y: 0,
        width: 120,
        height: 40,
    };

    /// Four cells in a hand-made tree: the first alone, the second and third
    /// stacked with the second shown, the fourth alone. The second is focused.
    fn stacked_view() -> (ServerState, ViewId, Vec<CellId>) {
        let (mut st, id) = columns_view(4);
        let ids: Vec<CellId> = st.views[0].cells.iter().map(|c| c.id).collect();
        let v = &mut st.views[0];
        let mut tree = LayoutNode::new_stack(ids[0]);
        tree.split_vertical(ids[0], ids[3]);
        tree.split_vertical(ids[0], ids[1]);
        tree.add_to_stack(ids[1], ids[2]);
        tree.activate(ids[1]);
        v.custom_tree = Some(tree);
        v.focused = 1;
        (st, id, ids)
    }

    fn shown(st: &ServerState) -> Vec<CellId> {
        let v = &st.views[0];
        let tree = v.custom_tree.clone().unwrap_or_else(|| v.auto_tree());
        layout::active_pane_ids(&tree)
    }

    fn stack_holding(st: &ServerState, cell: CellId) -> Vec<CellId> {
        let v = &st.views[0];
        let tree = v.custom_tree.clone().unwrap_or_else(|| v.auto_tree());
        layout::find_stack_for_pane(&tree, cell).expect("the cell is in the tree")
    }

    #[test]
    fn focusing_a_hidden_member_shows_it() {
        let (mut st, id, ids) = stacked_view();
        assert!(st.view_set_focus(id, ids[2]));
        assert_eq!(shown(&st), vec![ids[0], ids[2], ids[3]]);
        assert!(st.view_set_focus(id, ids[0]));
        assert_eq!(
            shown(&st),
            vec![ids[0], ids[2], ids[3]],
            "leaving a stack keeps the member it shows"
        );
    }

    #[test]
    fn removing_the_shown_focused_member_focuses_its_stack_mate() {
        // The third cell is the last of its stack, so the index rule would
        // focus the fourth, which is in another slot.
        let (mut st, id, ids) = stacked_view();
        st.view_set_focus(id, ids[2]);
        st.view_toggle_zoom(id, ZoomMode::Float).unwrap();
        assert!(st.view_remove_cell(id, ids[2]));
        assert_eq!(st.views[0].focused_id(), ids[1]);
        assert_eq!(st.views[0].zoom, None, "its float went with it");
        assert_eq!(shown(&st), vec![ids[0], ids[1], ids[3]]);
    }

    #[test]
    fn removing_any_other_cell_keeps_the_index_rule() {
        let (mut st, id, ids) = stacked_view();
        st.view_remove_cell(id, ids[2]);
        assert_eq!(st.views[0].focused_id(), ids[1], "a hidden member went");

        let (mut st, id, ids) = stacked_view();
        st.view_set_focus(id, ids[0]);
        st.view_set_focus(id, ids[2]);
        st.view_set_focus(id, ids[0]);
        st.view_remove_cell(id, ids[0]);
        assert_eq!(st.views[0].focused_id(), ids[1], "the next index");
        assert_eq!(
            shown(&st),
            vec![ids[1], ids[3]],
            "and it is shown, although its stack showed the other member"
        );
    }

    #[test]
    fn a_prune_shows_a_focused_cell_that_was_saved_hidden() {
        let (mut st, _, ids) = stacked_view();
        st.views[0].focused = 2;
        assert_eq!(shown(&st), vec![ids[0], ids[1], ids[3]]);
        st.prune_restored_views(&set(&[1, 2, 3, 4]), &set(&[]));
        assert_eq!(shown(&st), vec![ids[0], ids[2], ids[3]]);
    }

    fn monocle_view(n: usize, focused: usize) -> (ServerState, ViewId, Vec<CellId>) {
        let (mut st, id) = columns_view(n);
        st.views[0].layout = LayoutMode::Monocle(layout::MonocleLayout);
        st.views[0].focused = focused;
        let ids = st.views[0].cells.iter().map(|c| c.id).collect();
        (st, id, ids)
    }

    fn order(st: &ServerState) -> Vec<CellId> {
        st.views[0].cells.iter().map(|c| c.id).collect()
    }

    #[test]
    fn stacking_a_column_onto_the_next_leaves_three_slots_and_shows_the_mover() {
        for zoom in [None, Some(ZoomMode::Float), Some(ZoomMode::Fullscreen)] {
            let (mut st, id) = columns_view(4);
            let ids = order(&st);
            st.views[0].focused = 1;
            st.views[0].zoom = zoom;
            assert_eq!(st.view_stack_cell(id, ids[1], ids[2]), Ok(()));
            assert_eq!(shown(&st), vec![ids[0], ids[1], ids[3]]);
            assert_eq!(stack_holding(&st, ids[1]), vec![ids[2], ids[1]]);
            assert_eq!(st.views[0].focused_id(), ids[1]);
            assert_eq!(st.views[0].zoom, None, "{zoom:?} is released");
            assert_eq!(st.views[0].layout_name(), "custom");
            assert_eq!(order(&st), ids, "the cells are not reordered");
        }
    }

    /// The client sends the cell focused when the key was pressed, so another
    /// terminal may have moved focus since. Acting anyway would stack a cell
    /// beside a target picked for another cell, and take focus back.
    #[test]
    fn a_request_for_a_cell_that_is_not_focused_is_refused() {
        let (mut st, id) = columns_view(4);
        let ids = order(&st);
        st.views[0].focused = 1;
        let before = serde_json::to_string(&st).unwrap();
        assert_eq!(
            st.view_stack_cell(id, ids[3], ids[2]),
            Err("not the focused cell")
        );
        assert_eq!(serde_json::to_string(&st).unwrap(), before);

        let (mut st, id, ids) = stacked_view();
        let before = serde_json::to_string(&st).unwrap();
        assert_eq!(
            st.view_unstack_cell(id, ids[2], FocusDirection::Left),
            Err("not the focused cell")
        );
        assert!(
            !st.view_move_cell(id, ids[2], FocusDirection::Right, VIEW_AREA),
            "a move off the end of the stack is an unstack"
        );
        assert_eq!(serde_json::to_string(&st).unwrap(), before);
    }

    /// A tab's `PaneMove*` keeps a float while the pane moves along its stack
    /// and ends it when the pane leaves the stack, like any other unstack.
    #[test]
    fn a_float_stays_on_a_move_along_the_stack_and_ends_out_of_it() {
        let (mut st, id, ids) = stacked_view();
        st.views[0].zoom = Some(ZoomMode::Float);
        assert!(st.view_move_cell(id, ids[1], FocusDirection::Right, VIEW_AREA));
        assert_eq!(stack_holding(&st, ids[1]), vec![ids[2], ids[1]]);
        assert_eq!(st.views[0].zoom, Some(ZoomMode::Float));
        assert!(st.view_move_cell(id, ids[1], FocusDirection::Right, VIEW_AREA));
        assert_eq!(st.views[0].zoom, None);

        let (mut st, id, ids) = monocle_view(3, 1);
        st.views[0].zoom = Some(ZoomMode::Float);
        assert!(st.view_move_cell(id, ids[1], FocusDirection::Right, VIEW_AREA));
        assert_eq!(st.views[0].layout_name(), "monocle");
        assert_eq!(st.views[0].zoom, Some(ZoomMode::Float));
    }

    #[test]
    fn a_refused_stack_or_unstack_leaves_the_view_as_it_was() {
        let (mut st, id) = columns_view(3);
        let ids = order(&st);
        st.views[0].zoom = Some(ZoomMode::Fullscreen);
        let before = serde_json::to_string(&st).unwrap();
        assert!(st.view_stack_cell(id + 9, ids[0], ids[1]).is_err());
        assert!(st.view_stack_cell(id, 99, ids[1]).is_err());
        assert!(st.view_stack_cell(id, ids[0], 99).is_err());
        assert!(st.view_stack_cell(id, ids[0], ids[0]).is_err());
        assert!(st
            .view_unstack_cell(id + 9, ids[0], FocusDirection::Left)
            .is_err());
        assert!(st.view_unstack_cell(id, 99, FocusDirection::Left).is_err());
        assert!(st
            .view_unstack_cell(id, ids[0], FocusDirection::Left)
            .is_err());
        assert!(st.views[0].custom_tree.is_none());
        assert_eq!(serde_json::to_string(&st).unwrap(), before);

        let (mut st, id, ids) = stacked_view();
        let before = serde_json::to_string(&st).unwrap();
        assert!(st.view_stack_cell(id, ids[2], ids[1]).is_err());
        assert_eq!(serde_json::to_string(&st).unwrap(), before);
    }

    #[test]
    fn unstacking_gives_the_cell_a_slot_on_the_side_asked_for() {
        for (dir, direction, cell_first) in [
            (FocusDirection::Left, Direction::Vertical, true),
            (FocusDirection::Right, Direction::Vertical, false),
            (FocusDirection::Up, Direction::Horizontal, true),
            (FocusDirection::Down, Direction::Horizontal, false),
        ] {
            let (mut st, id, ids) = stacked_view();
            st.views[0].zoom = Some(ZoomMode::Fullscreen);
            assert_eq!(st.view_unstack_cell(id, ids[1], dir.clone()), Ok(()));
            let tree = st.views[0].custom_tree.as_ref().unwrap();
            let Some(LayoutNode::Split { direction: d, .. }) =
                layout::node_at(tree, &[false, true])
            else {
                panic!("{dir:?}: the slot is not split: {tree:?}");
            };
            assert_eq!(*d, direction, "{dir:?}");
            let (first, second) = sides_now(&st, id, &[false, true]);
            let want = if cell_first {
                (vec![ids[1]], vec![ids[2]])
            } else {
                (vec![ids[2]], vec![ids[1]])
            };
            assert_eq!((first, second), want, "{dir:?}");
            assert_eq!(st.views[0].focused_id(), ids[1]);
            assert_eq!(st.views[0].zoom, None);
        }
    }

    #[test]
    fn unstacking_from_monocle_leaves_the_stack_and_one_slot() {
        let (mut st, id, ids) = monocle_view(4, 1);
        assert_eq!(
            st.view_unstack_cell(id, ids[1], FocusDirection::Right),
            Ok(())
        );
        assert_eq!(stack_holding(&st, ids[0]), vec![ids[0], ids[2], ids[3]]);
        assert_eq!(stack_holding(&st, ids[1]), vec![ids[1]]);
        assert_eq!(st.views[0].focused_id(), ids[1]);
        assert_eq!(st.views[0].layout_name(), "custom");
    }

    #[test]
    fn a_move_goes_along_the_stack_and_then_out_of_it() {
        let (mut st, id, ids) = stacked_view();
        st.views[0].zoom = Some(ZoomMode::Fullscreen);
        assert!(st.view_move_cell(id, ids[1], FocusDirection::Right, VIEW_AREA));
        assert_eq!(stack_holding(&st, ids[1]), vec![ids[2], ids[1]]);
        assert_eq!(shown(&st), vec![ids[0], ids[1], ids[3]]);
        assert_eq!(st.views[0].zoom, Some(ZoomMode::Fullscreen));
        assert!(st.view_move_cell(id, ids[1], FocusDirection::Right, VIEW_AREA));
        assert_eq!(shown(&st), vec![ids[0], ids[2], ids[1], ids[3]]);
        assert_eq!(st.views[0].zoom, None);
    }

    #[test]
    fn moving_a_hidden_member_leaves_the_focused_one_shown() {
        let (mut st, id, ids) = stacked_view();
        assert!(st.view_move_cell(id, ids[2], FocusDirection::Left, VIEW_AREA));
        assert_eq!(stack_holding(&st, ids[1]), vec![ids[2], ids[1]]);
        assert_eq!(st.views[0].focused_id(), ids[1]);
        assert_eq!(shown(&st), vec![ids[0], ids[1], ids[3]]);
    }

    #[test]
    fn a_move_in_monocle_reorders_the_cells_and_stays_automatic_until_the_end() {
        let (mut st, id, ids) = monocle_view(3, 1);
        assert!(st.view_move_cell(id, ids[1], FocusDirection::Right, VIEW_AREA));
        assert_eq!(order(&st), vec![ids[0], ids[2], ids[1]]);
        assert_eq!(st.views[0].focused_id(), ids[1]);
        assert_eq!(st.views[0].layout_name(), "monocle");
        assert!(st.view_move_cell(id, ids[1], FocusDirection::Right, VIEW_AREA));
        assert_eq!(st.views[0].layout_name(), "custom");
        assert_eq!(stack_holding(&st, ids[1]), vec![ids[1]]);
    }

    #[test]
    fn a_resize_and_a_split_ratio_work_with_a_stack_on_one_side() {
        let (mut st, id, ids) = stacked_view();
        assert!(st.view_resize_cell(id, ids[1], FocusDirection::Left, 10));
        let (first, second) = sides_now(&st, id, &[false]);
        assert_eq!((first, second), (vec![ids[0]], vec![ids[1], ids[2]]));
        assert!(set_ratio(&mut st, id, &[false], Direction::Vertical, 0.3));
        assert_eq!(ratio_at(&st, &[false]), Some(0.3));
        assert_eq!(shown(&st), vec![ids[0], ids[1], ids[3]]);
    }

    #[test]
    fn view_move_to_a_neighbor_reorders_cells_and_keeps_grid() {
        let (mut st, id, ids) = four_cell_grid_view();
        st.views[0].focused = 2;
        st.view_move_cell(id, ids[2], FocusDirection::Up, VIEW_AREA);
        let v = &st.views[0];
        assert_eq!(v.layout_name(), "grid");
        assert!(v.custom_tree.is_none());
        let order: Vec<CellId> = v.cells.iter().map(|c| c.id).collect();
        assert_eq!(order, vec![ids[2], ids[1], ids[0], ids[3]]);
        assert_eq!(v.focused, 0, "focus follows the moved cell");
        assert_eq!(v.focused_id(), ids[2]);
    }

    #[test]
    fn view_move_of_an_unfocused_cell_keeps_focus_on_the_focused_cell() {
        let (mut st, id, ids) = four_cell_grid_view();
        st.views[0].focused = 3;
        st.view_move_cell(id, ids[0], FocusDirection::Right, VIEW_AREA);
        let v = &st.views[0];
        assert_eq!(v.layout_name(), "grid");
        assert_eq!(v.focused_id(), ids[3]);
    }

    #[test]
    fn view_move_at_the_edge_relocates_and_ejects_to_custom() {
        let (mut st, id, ids) = four_cell_grid_view();
        st.views[0].focused = 0;
        st.view_move_cell(id, ids[0], FocusDirection::Up, VIEW_AREA);
        let v = &st.views[0];
        assert_eq!(v.layout_name(), "custom");
        let order: Vec<CellId> = v.cells.iter().map(|c| c.id).collect();
        assert_eq!(order, ids, "a relocate does not reorder cells");
    }

    #[test]
    fn view_move_in_a_custom_view_swaps_in_the_tree() {
        let (mut st, id, ids) = four_cell_grid_view();
        {
            let v = st.find_view_mut(id).unwrap();
            v.custom_tree = Some(v.auto_tree());
            v.focused = 2;
        }
        st.view_move_cell(id, ids[2], FocusDirection::Up, VIEW_AREA);
        let v = &st.views[0];
        assert_eq!(v.layout_name(), "custom");
        let order: Vec<CellId> = v.cells.iter().map(|c| c.id).collect();
        assert_eq!(order, ids);
        let rects = layout::compute_layout(v.custom_tree.as_ref().unwrap(), VIEW_AREA, 0);
        let top_left = rects.iter().find(|(_, r)| r.x == 0 && r.y == 0).unwrap().0;
        assert_eq!(top_left, ids[2]);
    }

    fn four_pane_tab(mode: LayoutMode) -> Tab {
        let mut tab = Tab::with_pane(1, "t", 1, mode);
        tab.pane_order = vec![1, 2, 3, 4];
        tab.focused_pane = 3;
        tab.rebuild_if_automatic();
        tab
    }

    #[test]
    fn tab_swap_with_a_neighbor_keeps_the_automatic_layout() {
        for mode in [
            LayoutMode::Grid(GridLayout),
            LayoutMode::Bsp(layout::BspLayout),
        ] {
            let mut tab = four_pane_tab(mode);
            let name = tab.layout_mode.name().to_string();
            let before = layout::compute_layout(&tab.layout, VIEW_AREA, 0);
            let neighbor = find_neighbor(&tab.layout, VIEW_AREA, 3, FocusDirection::Up, 0)
                .expect("a pane above 3");
            tab.swap_focused_with(neighbor, VIEW_AREA);
            assert_eq!(tab.layout_mode.name(), name);
            assert_eq!(tab.focused_pane, 3);
            let after = layout::compute_layout(&tab.layout, VIEW_AREA, 0);
            let rect_of = |rects: &[(PaneId, Rect)], p| rects.iter().find(|r| r.0 == p).unwrap().1;
            assert_eq!(rect_of(&after, 3), rect_of(&before, neighbor), "[{name}]");
            assert_eq!(rect_of(&after, neighbor), rect_of(&before, 3), "[{name}]");
            tab.rebuild_if_automatic();
            assert_eq!(
                layout::compute_layout(&tab.layout, VIEW_AREA, 0),
                after,
                "[{name}] a later rebuild keeps the swap"
            );
        }
    }

    #[test]
    fn tab_swap_in_a_drifted_automatic_tree_ejects_to_custom() {
        let mut tab = four_pane_tab(LayoutMode::Grid(GridLayout));
        if let LayoutNode::Split { ratio, .. } = &mut tab.layout {
            *ratio = 0.3;
        }
        let neighbor = find_neighbor(&tab.layout, VIEW_AREA, 3, FocusDirection::Up, 0).unwrap();
        tab.swap_focused_with(neighbor, VIEW_AREA);
        assert_eq!(tab.layout_mode.name(), "custom");
        assert_eq!(tab.pane_order, vec![1, 2, 3, 4]);
    }

    /// The names `view_cycle_layout` visits from `id`'s current layout, in
    /// cycle order starting from the first automatic layout.
    fn view_cycle_names(st: &mut ServerState, id: ViewId, enabled: &EnabledLayouts) -> Vec<String> {
        let mut seen = Vec::new();
        for _ in 0..LayoutMode::automatic_modes().len() {
            st.view_cycle_layout(id, enabled);
            let name = st.views[0].layout_name().to_string();
            if !seen.contains(&name) {
                seen.push(name);
            }
        }
        let order: Vec<String> = LayoutMode::automatic_modes()
            .iter()
            .map(|m| m.name().to_string())
            .collect();
        seen.sort_by_key(|n| order.iter().position(|o| o == n));
        seen
    }

    #[test]
    fn view_layout_choices_are_the_view_cycle() {
        let no_grid = EnabledLayouts {
            grid: false,
            ..EnabledLayouts::default()
        };
        for enabled in [EnabledLayouts::default(), no_grid] {
            let mut st = ServerState::new();
            let id = st.view_create("V".into(), &enabled);
            st.view_add_cells(
                id,
                vec![(ConnDescriptor::Local, 1), (ConnDescriptor::Local, 2)],
                &HashMap::new(),
            );
            let (choices, current) = st.view_layout_choices(id, &enabled).expect("view");
            assert_eq!(current, st.views[0].layout_name());
            assert_eq!(choices, view_cycle_names(&mut st, id, &enabled));
            assert!(!choices.iter().any(|c| c == "custom"));
        }
    }

    #[test]
    fn view_layout_choices_mark_custom_but_never_offer_it() {
        let mut st = ServerState::new();
        let id = st.view_create("V".into(), &EnabledLayouts::default());
        st.view_add_cells(
            id,
            vec![(ConnDescriptor::Local, 1), (ConnDescriptor::Local, 2)],
            &HashMap::new(),
        );
        {
            let v = st.find_view_mut(id).unwrap();
            v.custom_tree = Some(v.auto_tree());
        }
        let (choices, current) = st
            .view_layout_choices(id, &EnabledLayouts::default())
            .expect("view");
        assert_eq!(current, "custom");
        assert!(!choices.iter().any(|c| c == "custom"));
        assert_eq!(
            st.view_layout_choices(id + 1, &EnabledLayouts::default()),
            None
        );
    }

    #[test]
    fn view_set_layout_switches_and_drops_the_custom_tree() {
        let enabled = EnabledLayouts::default();
        let mut st = ServerState::new();
        let id = st.view_create("V".into(), &enabled);
        st.view_add_cells(
            id,
            vec![(ConnDescriptor::Local, 1), (ConnDescriptor::Local, 2)],
            &HashMap::new(),
        );
        st.view_toggle_zoom(id, ZoomMode::Fullscreen).unwrap();
        assert_eq!(st.view_set_layout(id, "grid", &enabled), Ok(false));
        assert_eq!(st.view_set_layout(id, "rows", &enabled), Ok(true));
        assert_eq!(st.views[0].layout_name(), "rows");
        assert_eq!(
            st.views[0].zoom,
            Some(ZoomMode::Fullscreen),
            "a switch keeps a fullscreen zoom, as a cycle does"
        );
        {
            let v = st.find_view_mut(id).unwrap();
            v.custom_tree = Some(v.auto_tree());
        }
        assert_eq!(st.view_set_layout(id, "rows", &enabled), Ok(true));
        assert!(st.views[0].custom_tree.is_none());
        assert_eq!(st.views[0].layout_name(), "rows");
    }

    #[test]
    fn view_set_layout_refuses_what_the_list_never_offers() {
        let enabled = EnabledLayouts {
            columns: false,
            ..EnabledLayouts::default()
        };
        let mut st = ServerState::new();
        let id = st.view_create("V".into(), &enabled);
        for (name, why) in [
            ("columns", "disabled under [layouts]"),
            ("custom", "custom is not offered for a view"),
            ("spiral", "unknown layout"),
        ] {
            assert_eq!(st.view_set_layout(id, name, &enabled), Err(why));
        }
        assert_eq!(
            st.view_set_layout(id + 1, "rows", &enabled),
            Err("no such view")
        );
        assert_eq!(st.views[0].layout_name(), "grid");
    }

    #[test]
    fn view_cycle_layout_and_zoom_toggle() {
        let mut st = ServerState::new();
        let id = st.view_create("V".into(), &EnabledLayouts::default());
        st.view_add_cells(
            id,
            vec![(ConnDescriptor::Local, 1), (ConnDescriptor::Local, 2)],
            &HashMap::new(),
        );
        assert_eq!(st.views[0].layout_name(), "grid");
        {
            let v = st.find_view_mut(id).unwrap();
            v.custom_tree = Some(v.auto_tree());
        }
        assert_eq!(st.views[0].layout_name(), "custom");
        st.view_cycle_layout(id, &EnabledLayouts::default());
        assert!(
            st.views[0].custom_tree.is_none(),
            "cycling layout drops the custom tree"
        );
        assert_ne!(st.views[0].layout_name(), "custom");
        assert_eq!(st.views[0].zoom, None);
        st.view_toggle_zoom(id, ZoomMode::Float).unwrap();
        assert_eq!(st.views[0].zoom, Some(ZoomMode::Float));
        st.view_toggle_zoom(id, ZoomMode::Fullscreen).unwrap();
        assert_eq!(st.views[0].zoom, None, "either kind releases either");
    }

    #[test]
    fn a_view_refuses_a_fullscreen_zoom_in_monocle_only_while_it_stacks() {
        let mut st = ServerState::new();
        let enabled = EnabledLayouts::default();
        let id = st.view_create("V".into(), &enabled);
        st.view_add_cells(
            id,
            vec![(ConnDescriptor::Local, 1), (ConnDescriptor::Local, 2)],
            &HashMap::new(),
        );
        st.view_set_layout(id, "monocle", &enabled).unwrap();
        assert!(st.view_toggle_zoom(id, ZoomMode::Fullscreen).is_err());
        assert_eq!(st.views[0].zoom, None);
        st.view_toggle_zoom(id, ZoomMode::Float).unwrap();
        st.view_toggle_zoom(id, ZoomMode::Fullscreen).unwrap();
        assert_eq!(st.views[0].zoom, None, "releasing is never refused");

        let v = st.find_view_mut(id).unwrap();
        v.custom_tree = Some(v.auto_tree());
        st.view_toggle_zoom(id, ZoomMode::Fullscreen).unwrap();
        assert_eq!(st.views[0].zoom, Some(ZoomMode::Fullscreen));
    }

    #[test]
    fn a_focus_move_ends_a_view_float_and_carries_a_fullscreen_zoom() {
        let mut st = ServerState::new();
        let id = st.view_create("V".into(), &EnabledLayouts::default());
        st.view_add_cells(
            id,
            vec![(ConnDescriptor::Local, 1), (ConnDescriptor::Local, 2)],
            &HashMap::new(),
        );
        let (first, second) = (st.views[0].cells[0].id, st.views[0].cells[1].id);
        st.view_toggle_zoom(id, ZoomMode::Float).unwrap();
        st.view_set_focus(id, first);
        assert_eq!(
            st.views[0].zoom,
            Some(ZoomMode::Float),
            "focus did not move"
        );
        st.view_set_focus(id, second);
        assert_eq!(st.views[0].zoom, None);

        st.view_toggle_zoom(id, ZoomMode::Fullscreen).unwrap();
        st.view_set_focus(id, first);
        assert_eq!(st.views[0].zoom, Some(ZoomMode::Fullscreen));
        assert!(!st.view_release_float(id), "not a float");
    }

    #[test]
    fn view_layout_skips_disabled_layouts() {
        let enabled = EnabledLayouts {
            grid: false,
            columns: false,
            ..EnabledLayouts::default()
        };
        let mut st = ServerState::new();
        let id = st.view_create("V".into(), &enabled);
        assert_eq!(
            st.views[0].layout_name(),
            "bsp",
            "Grid disabled: first enabled"
        );
        let names: Vec<String> = (0..7)
            .map(|_| {
                st.view_cycle_layout(id, &enabled);
                st.views[0].layout_name().to_string()
            })
            .collect();
        assert_eq!(
            names,
            [
                "master",
                "master_left",
                "master_right",
                "monocle",
                "rows",
                "bsp",
                "master"
            ]
        );
    }

    fn view_with_three_cells() -> (ServerState, ViewId, Vec<CellId>) {
        let mut st = ServerState::new();
        let id = st.view_create("V".into(), &EnabledLayouts::default());
        st.view_add_cells(
            id,
            (1..=3).map(|p| (ConnDescriptor::Local, p)).collect(),
            &HashMap::new(),
        );
        let cells = st.views[0].cells.iter().map(|c| c.id).collect();
        (st, id, cells)
    }

    fn view_master(st: &ServerState) -> Option<CellId> {
        match &st.views[0].layout {
            LayoutMode::Master(m) => m.master_pane,
            other => panic!("expected a master layout, got {}", other.name()),
        }
    }

    #[test]
    fn a_view_keeps_its_master_between_master_layouts_only() {
        let enabled = EnabledLayouts::default();
        let (mut st, id, cells) = view_with_three_cells();
        assert_eq!(st.view_set_layout(id, "master_left", &enabled), Ok(true));
        st.view_set_focus(id, cells[2]);
        assert!(st.view_set_master(id));
        assert_eq!(st.views[0].layout_name(), "master_left");
        assert_eq!(view_master(&st), Some(cells[2]));

        st.view_cycle_layout(id, &enabled);
        assert_eq!(st.views[0].layout_name(), "master_right");
        assert_eq!(view_master(&st), Some(cells[2]), "through the cycle");

        assert_eq!(st.view_set_layout(id, "master", &enabled), Ok(true));
        assert_eq!(st.views[0].layout_name(), "master");
        assert_eq!(view_master(&st), Some(cells[2]), "through the switcher");

        assert_eq!(st.view_set_layout(id, "grid", &enabled), Ok(true));
        assert_eq!(st.view_set_layout(id, "master_left", &enabled), Ok(true));
        assert_eq!(view_master(&st), None, "grid forgot it");

        st.view_set_focus(id, cells[2]);
        assert!(st.view_set_master(id));
        assert_eq!(view_master(&st), Some(cells[2]));
        assert!(st.view_resize_cell(id, cells[0], FocusDirection::Left, 5));
        assert_eq!(st.views[0].layout_name(), "custom");
        assert_eq!(st.view_set_layout(id, "master_right", &enabled), Ok(true));
        assert_eq!(view_master(&st), None, "a hand arrangement forgot it");
        assert_eq!(st.view_set_layout(id, "master", &enabled), Ok(true));
        assert_eq!(view_master(&st), None, "and stays forgotten");
    }

    #[test]
    fn a_stack_onto_a_side_master_takes_its_slot_and_a_switch_forgets_the_master() {
        let enabled = EnabledLayouts::default();
        let (mut st, id) = columns_view(4);
        let ids = order(&st);
        assert_eq!(st.view_set_layout(id, "master_left", &enabled), Ok(true));
        st.view_set_focus(id, ids[1]);
        assert!(st.view_set_master(id));
        st.view_set_focus(id, ids[3]);

        assert_eq!(st.view_stack_cell(id, ids[3], ids[1]), Ok(()));
        assert_eq!(st.views[0].layout_name(), "custom");
        assert_eq!(stack_holding(&st, ids[3]), vec![ids[1], ids[3]]);
        assert_eq!(
            sides_now(&st, id, &[]),
            (vec![ids[1], ids[3]], vec![ids[0], ids[2]]),
            "the stack holds the master's slot on the left"
        );
        assert_eq!(shown(&st), vec![ids[3], ids[0], ids[2]]);

        st.view_cycle_layout(id, &enabled);
        assert_eq!(st.views[0].layout_name(), "master_right");
        assert!(st.views[0].custom_tree.is_none(), "the stack went");
        assert_eq!(view_master(&st), None, "and so did the chosen master");
    }

    #[test]
    fn view_set_master_outside_a_master_layout_gives_the_centred_one() {
        let enabled = EnabledLayouts::default();
        let (mut st, id, cells) = view_with_three_cells();
        assert!(st.view_set_master(id));
        assert_eq!(st.views[0].layout_name(), "master", "from grid");

        assert_eq!(st.view_set_layout(id, "master_right", &enabled), Ok(true));
        assert!(st.view_resize_cell(id, cells[0], FocusDirection::Left, 5));
        assert_eq!(st.views[0].layout_name(), "custom");
        assert!(st.view_set_master(id));
        assert_eq!(
            st.views[0].layout_name(),
            "master",
            "from a hand arrangement that started as master_right"
        );
    }

    #[test]
    fn view_set_master_promotes_focused_cell() {
        let mut st = ServerState::new();
        let id = st.view_create("V".into(), &EnabledLayouts::default());
        st.view_add_cells(
            id,
            vec![(ConnDescriptor::Local, 1), (ConnDescriptor::Local, 2)],
            &HashMap::new(),
        );
        let c1 = st.views[0].cells[1].id;
        st.view_set_focus(id, c1);
        // A manual arrangement and a zoom are both live before the promotion.
        {
            let v = st.find_view_mut(id).unwrap();
            v.custom_tree = Some(v.auto_tree());
            v.zoom = Some(ZoomMode::Fullscreen);
        }
        assert_eq!(st.views[0].layout_name(), "custom");

        st.view_set_master(id);

        assert_eq!(st.views[0].layout_name(), "master");
        assert!(
            st.views[0].custom_tree.is_none(),
            "promoting a master rebuilds the arrangement"
        );
        assert_eq!(
            st.views[0].zoom, None,
            "promoting a master releases the zoom"
        );
        match st.views[0].layout {
            LayoutMode::Master(ref m) => assert_eq!(m.master_pane, Some(c1)),
            ref other => panic!("expected Master, got {other:?}"),
        }

        // Re-promoting inside Master keeps the user's ratio and re-points the
        // master slot at the newly focused cell.
        if let LayoutMode::Master(ref mut m) = st.find_view_mut(id).unwrap().layout {
            m.master_ratio = 0.25;
        }
        let c0 = st.views[0].cells[0].id;
        st.view_set_focus(id, c0);
        st.view_set_master(id);
        match st.views[0].layout {
            LayoutMode::Master(ref m) => {
                assert_eq!(m.master_pane, Some(c0));
                assert_eq!(m.master_ratio, 0.25, "an existing Master keeps its ratio");
            }
            ref other => panic!("expected Master, got {other:?}"),
        }

        // Unknown view / empty view are fail-silent.
        st.view_set_master(999);
        let empty = st.view_create("E".into(), &EnabledLayouts::default());
        st.view_set_master(empty);
        assert_eq!(st.views[1].layout_name(), "grid");
    }

    #[test]
    fn view_set_focus_and_delete_are_id_safe() {
        let mut st = ServerState::new();
        let id = st.view_create("V".into(), &EnabledLayouts::default());
        st.view_add_cells(
            id,
            vec![(ConnDescriptor::Local, 1), (ConnDescriptor::Local, 2)],
            &HashMap::new(),
        );
        let c1 = st.views[0].cells[1].id;
        st.view_set_focus(id, c1);
        assert_eq!(st.views[0].focused, 1);
        // Unknown view / cell ids are fail-silent (no panic).
        st.view_set_focus(999, c1);
        st.view_remove_cell(id, 999);
        st.view_delete(999);
        assert_eq!(st.views.len(), 1);
        st.view_delete(id);
        assert!(st.views.is_empty());
    }

    #[test]
    fn test_next_pane_id() {
        let mut state = ServerState::new();
        assert_eq!(state.next_pane_id(), 1);
        assert_eq!(state.next_pane_id(), 2);
        assert_eq!(state.next_pane_id(), 3);
    }

    #[test]
    fn test_reserve_ids_above_prevents_collision() {
        // A dormant snapshot that used pane ids 1..=3.
        let mut dormant = ServerState::new();
        dormant
            .create_session(
                "alpha",
                None,
                BorderStyle::ZellijStyle,
                LayoutMode::default(),
            )
            .unwrap();
        dormant
            .create_session(
                "beta",
                None,
                BorderStyle::ZellijStyle,
                LayoutMode::default(),
            )
            .unwrap();

        // A fresh live state would otherwise start allocating at pane id 1,
        // colliding with the dormant snapshot.
        let mut live = ServerState::new();
        live.reserve_ids_above(&dormant);

        // The next live pane id must exceed every id the dormant snapshot used.
        let next = live.next_pane_id();
        assert!(
            next >= dormant.next_pane_id,
            "live next_pane_id {next} should be >= dormant next {}",
            dormant.next_pane_id
        );
        assert!(next > 2);
    }

    /// Build a session named `s` with `n` tabs and return the ordered list of
    /// their tab ids. `create_tab` leaves `active_tab` pointing at the last tab.
    fn state_with_tabs(n: usize) -> (ServerState, Vec<TabId>) {
        let mut state = ServerState::new();
        state
            .create_session("s", None, BorderStyle::ZellijStyle, LayoutMode::default())
            .unwrap();
        for i in 1..n {
            state
                .create_tab("s", &format!("Tab {}", i + 1), LayoutMode::default())
                .unwrap();
        }
        let ids: Vec<TabId> = state.sessions["s"].tabs.iter().map(|t| t.id).collect();
        assert_eq!(ids.len(), n);
        (state, ids)
    }

    fn tab_order(state: &ServerState) -> Vec<TabId> {
        state.sessions["s"].tabs.iter().map(|t| t.id).collect()
    }

    #[test]
    fn test_move_tab_clamps_high_delta() {
        let (mut state, ids) = state_with_tabs(4);
        // Move the first tab far right; destination saturates at the last slot.
        state.move_tab("s", 0, 100).unwrap();
        assert_eq!(tab_order(&state), vec![ids[1], ids[2], ids[3], ids[0]]);
    }

    #[test]
    fn test_move_tab_clamps_low_delta() {
        let (mut state, ids) = state_with_tabs(4);
        // Move the last tab far left; destination saturates at the first slot.
        state.move_tab("s", 3, -100).unwrap();
        assert_eq!(tab_order(&state), vec![ids[3], ids[0], ids[1], ids[2]]);
    }

    #[test]
    fn test_move_tab_preserves_active_by_identity() {
        let (mut state, ids) = state_with_tabs(4);
        // Make tab index 1 the active one.
        state.sessions.get_mut("s").unwrap().active_tab = 1;
        // Move a *different* (non-active) tab across it: index 3 -> front.
        state.move_tab("s", 3, -3).unwrap();
        assert_eq!(tab_order(&state), vec![ids[3], ids[0], ids[1], ids[2]]);
        // active_tab must still point at the same tab (ids[1]), now at index 2.
        assert_eq!(state.sessions["s"].active_tab, 2);
        assert_eq!(state.sessions["s"].tabs[2].id, ids[1]);
    }

    #[test]
    fn test_move_tab_noop_leaves_state_unchanged() {
        let (mut state, ids) = state_with_tabs(4);
        state.sessions.get_mut("s").unwrap().active_tab = 2;
        // delta 0 is a no-op.
        state.move_tab("s", 1, 0).unwrap();
        assert_eq!(tab_order(&state), ids);
        assert_eq!(state.sessions["s"].active_tab, 2);
    }

    #[test]
    fn test_move_tab_out_of_range_index_errors() {
        let (mut state, _ids) = state_with_tabs(3);
        assert!(state.move_tab("s", 10, 1).is_err());
    }

    #[test]
    fn test_move_tab_missing_session_errors() {
        let mut state = ServerState::new();
        assert!(state.move_tab("nope", 0, 1).is_err());
    }

    #[test]
    fn test_create_session() {
        let mut state = ServerState::new();
        let pane_id = state
            .create_session(
                "test",
                None,
                BorderStyle::ZellijStyle,
                LayoutMode::default(),
            )
            .unwrap();
        assert_eq!(pane_id, 1);

        let sess = state.sessions.get("test").unwrap();
        assert_eq!(sess.name, "test");
        assert!(sess.folder.is_none());
        assert_eq!(sess.tabs.len(), 1);
        assert_eq!(sess.active_tab, 0);
    }

    #[test]
    fn test_create_session_with_folder() {
        let mut state = ServerState::new();
        state
            .create_session(
                "test",
                Some("work"),
                BorderStyle::ZellijStyle,
                LayoutMode::default(),
            )
            .unwrap();

        assert!(state.folders.contains_key("work"));
        let folder = state.folders.get("work").unwrap();
        assert_eq!(folder.session_ids, vec!["test"]);

        let sess = state.sessions.get("test").unwrap();
        assert_eq!(sess.folder, Some("work".to_string()));
    }

    #[test]
    fn test_create_session_duplicate_name() {
        let mut state = ServerState::new();
        state
            .create_session(
                "test",
                None,
                BorderStyle::ZellijStyle,
                LayoutMode::default(),
            )
            .unwrap();
        let result = state.create_session(
            "test",
            None,
            BorderStyle::ZellijStyle,
            LayoutMode::default(),
        );
        assert!(result.is_err());
    }

    #[test]
    fn test_rename_session() {
        let mut state = ServerState::new();
        state
            .create_session(
                "old",
                Some("folder"),
                BorderStyle::ZellijStyle,
                LayoutMode::default(),
            )
            .unwrap();
        state.rename_session("old", "new").unwrap();

        assert!(!state.sessions.contains_key("old"));
        assert!(state.sessions.contains_key("new"));

        let folder = state.folders.get("folder").unwrap();
        assert!(folder.session_ids.contains(&"new".to_string()));
        assert!(!folder.session_ids.contains(&"old".to_string()));
    }

    #[test]
    fn test_rename_session_duplicate() {
        let mut state = ServerState::new();
        state
            .create_session("a", None, BorderStyle::ZellijStyle, LayoutMode::default())
            .unwrap();
        state
            .create_session("b", None, BorderStyle::ZellijStyle, LayoutMode::default())
            .unwrap();

        let result = state.rename_session("a", "b");
        assert!(result.is_err());
    }

    #[test]
    fn test_rename_session_same_name() {
        let mut state = ServerState::new();
        state
            .create_session("a", None, BorderStyle::ZellijStyle, LayoutMode::default())
            .unwrap();
        state.rename_session("a", "a").unwrap();
    }

    #[test]
    fn test_delete_session() {
        let mut state = ServerState::new();
        state
            .create_session(
                "test",
                Some("folder"),
                BorderStyle::ZellijStyle,
                LayoutMode::default(),
            )
            .unwrap();
        let pane_ids = state.delete_session("test").unwrap();

        assert_eq!(pane_ids, vec![1]);
        assert!(!state.sessions.contains_key("test"));

        let folder = state.folders.get("folder").unwrap();
        assert!(folder.session_ids.is_empty());
    }

    #[test]
    fn test_delete_session_not_found() {
        let mut state = ServerState::new();
        assert!(state.delete_session("nope").is_err());
    }

    #[test]
    fn test_list_sessions() {
        let mut state = ServerState::new();
        state
            .create_session("b", None, BorderStyle::ZellijStyle, LayoutMode::default())
            .unwrap();
        state
            .create_session(
                "a",
                Some("f"),
                BorderStyle::ZellijStyle,
                LayoutMode::default(),
            )
            .unwrap();

        let list = state.list_sessions();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].name, "a");
        assert_eq!(list[0].folder, Some("f".to_string()));
        assert_eq!(list[1].name, "b");
        assert!(list[1].folder.is_none());
    }

    #[test]
    fn test_create_folder() {
        let mut state = ServerState::new();
        state.create_folder("work").unwrap();
        assert!(state.folders.contains_key("work"));
    }

    #[test]
    fn test_create_folder_duplicate() {
        let mut state = ServerState::new();
        state.create_folder("work").unwrap();
        assert!(state.create_folder("work").is_err());
    }

    #[test]
    fn test_rename_folder() {
        let mut state = ServerState::new();
        state.create_folder("old").unwrap();
        state
            .create_session(
                "s",
                Some("old"),
                BorderStyle::ZellijStyle,
                LayoutMode::default(),
            )
            .unwrap();
        state.rename_folder("old", "new").unwrap();

        assert!(!state.folders.contains_key("old"));
        assert!(state.folders.contains_key("new"));

        let sess = state.sessions.get("s").unwrap();
        assert_eq!(sess.folder, Some("new".to_string()));
    }

    #[test]
    fn test_delete_folder_empty() {
        let mut state = ServerState::new();
        state.create_folder("work").unwrap();
        state.delete_folder("work").unwrap();
        assert!(!state.folders.contains_key("work"));
    }

    #[test]
    fn test_delete_folder_not_empty() {
        let mut state = ServerState::new();
        state
            .create_session(
                "s",
                Some("work"),
                BorderStyle::ZellijStyle,
                LayoutMode::default(),
            )
            .unwrap();
        assert!(state.delete_folder("work").is_err());
    }

    #[test]
    fn test_list_folders() {
        let mut state = ServerState::new();
        state.create_folder("b").unwrap();
        state.create_folder("a").unwrap();

        let list = state.list_folders();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].name, "a");
        assert_eq!(list[1].name, "b");
    }

    #[test]
    fn test_create_tab() {
        let mut state = ServerState::new();
        state
            .create_session("s", None, BorderStyle::ZellijStyle, LayoutMode::default())
            .unwrap();
        let pane_id = state
            .create_tab("s", "new-tab", LayoutMode::default())
            .unwrap();

        let sess = state.sessions.get("s").unwrap();
        assert_eq!(sess.tabs.len(), 2);
        assert_eq!(sess.active_tab, 1);
        assert_eq!(sess.tabs[1].name, "new-tab");
        assert_eq!(sess.tabs[1].focused_pane, pane_id);
    }

    fn create_plain_session(st: &mut ServerState, name: &str) -> PaneId {
        st.create_session(name, None, BorderStyle::ZellijStyle, LayoutMode::default())
            .unwrap()
    }

    #[test]
    fn locate_pane_finds_a_pane_in_a_background_tab_of_another_session() {
        let mut st = ServerState::new();
        create_plain_session(&mut st, "a");
        let b_pane = create_plain_session(&mut st, "b");
        let b_tab1_pane = st.create_tab("b", "t1", LayoutMode::default()).unwrap();
        assert_eq!(st.locate_pane(b_pane), Some(("b".to_string(), 0)));
        assert_eq!(st.locate_pane(b_tab1_pane), Some(("b".to_string(), 1)));
    }

    #[test]
    fn reserved_pane_ids_are_never_issued() {
        let mut st = ServerState::new();
        st.reserve_pane_ids_through(40);
        assert_eq!(st.next_pane_id(), 41);
        st.reserve_pane_ids_through(10);
        assert_eq!(
            st.next_pane_id(),
            42,
            "a lower reservation moved the counter back"
        );
    }

    #[test]
    fn reserving_the_largest_id_does_not_overflow() {
        let mut st = ServerState::new();
        st.reserve_pane_ids_through(PaneId::MAX);
        assert_eq!(st.peek_next_pane_id(), PaneId::MAX);
    }

    #[test]
    fn is_popup_is_true_only_for_a_tabs_popup() {
        let mut st = ServerState::new();
        let pane = create_plain_session(&mut st, "a");
        let popup = st.next_pane_id();
        assert!(!st.is_popup(popup));
        st.sessions.get_mut("a").unwrap().tabs[0].popup_pane = Some(popup);
        assert!(st.is_popup(popup));
        assert!(!st.is_popup(pane));
    }

    #[test]
    fn locate_pane_is_none_for_an_unknown_id_and_for_the_popup() {
        let mut st = ServerState::new();
        create_plain_session(&mut st, "a");
        assert_eq!(st.locate_pane(9_999), None);
        let popup = st.next_pane_id();
        st.sessions.get_mut("a").unwrap().tabs[0].popup_pane = Some(popup);
        assert_eq!(st.locate_pane(popup), None, "a popup is in no tab's panes");
    }

    #[test]
    fn test_close_tab() {
        let mut state = ServerState::new();
        state
            .create_session("s", None, BorderStyle::ZellijStyle, LayoutMode::default())
            .unwrap();
        state
            .create_tab("s", "tab2", LayoutMode::default())
            .unwrap();

        let (pane_ids, deleted) = state.close_tab("s", 0).unwrap();
        assert!(!deleted);
        assert_eq!(pane_ids.len(), 1);

        let sess = state.sessions.get("s").unwrap();
        assert_eq!(sess.tabs.len(), 1);
        assert_eq!(sess.active_tab, 0);
    }

    #[test]
    fn test_close_last_tab_deletes_session() {
        let mut state = ServerState::new();
        state
            .create_session(
                "s",
                Some("f"),
                BorderStyle::ZellijStyle,
                LayoutMode::default(),
            )
            .unwrap();

        let (pane_ids, deleted) = state.close_tab("s", 0).unwrap();
        assert!(deleted);
        assert_eq!(pane_ids.len(), 1);
        assert!(!state.sessions.contains_key("s"));

        // Session should be removed from folder too.
        let folder = state.folders.get("f").unwrap();
        assert!(folder.session_ids.is_empty());
    }

    #[test]
    fn test_rename_tab() {
        let mut state = ServerState::new();
        state
            .create_session("s", None, BorderStyle::ZellijStyle, LayoutMode::default())
            .unwrap();
        state.rename_tab("s", 0, "renamed").unwrap();

        let sess = state.sessions.get("s").unwrap();
        assert_eq!(sess.tabs[0].name, "renamed");
    }

    #[test]
    fn test_goto_tab() {
        let mut state = ServerState::new();
        state
            .create_session("s", None, BorderStyle::ZellijStyle, LayoutMode::default())
            .unwrap();
        state
            .create_tab("s", "tab2", LayoutMode::default())
            .unwrap();
        state.goto_tab("s", 0).unwrap();

        let sess = state.sessions.get("s").unwrap();
        assert_eq!(sess.active_tab, 0);
    }

    #[test]
    fn test_record_activity_background_tab_only() {
        let mut state = ServerState::new();
        state
            .create_session("s", None, BorderStyle::ZellijStyle, LayoutMode::default())
            .unwrap();
        // pane 1 is in tab 0 (initially active). Create tab 1 (now active) with
        // pane 2. So tab 0 is now a background tab holding pane 1.
        let pane2 = state
            .create_tab("s", "tab2", LayoutMode::default())
            .unwrap();
        let now = Instant::now();

        // Output on the background tab's pane => Activity.
        state.record_pane_activity(1, false, now);
        let sess = state.sessions.get("s").unwrap();
        assert_eq!(sess.tabs[0].activity, TabActivity::Activity);
        assert!(sess.tabs[0].last_output.is_some());
        // The active (foreground) tab never accrues activity.
        assert_eq!(sess.tabs[1].activity, TabActivity::None);

        // Output on the active tab's pane => still None.
        state.record_pane_activity(pane2, false, now);
        let sess = state.sessions.get("s").unwrap();
        assert_eq!(sess.tabs[1].activity, TabActivity::None);
    }

    #[test]
    fn test_record_activity_bell_wins_and_no_downgrade() {
        let mut state = ServerState::new();
        state
            .create_session("s", None, BorderStyle::ZellijStyle, LayoutMode::default())
            .unwrap();
        state
            .create_tab("s", "tab2", LayoutMode::default())
            .unwrap();
        let now = Instant::now();

        // Bell on background tab 0 => Bell.
        state.record_pane_activity(1, true, now);
        assert_eq!(
            state.sessions.get("s").unwrap().tabs[0].activity,
            TabActivity::Bell
        );

        // Subsequent plain output must NOT downgrade Bell to Activity.
        state.record_pane_activity(1, false, now);
        assert_eq!(
            state.sessions.get("s").unwrap().tabs[0].activity,
            TabActivity::Bell
        );
    }

    #[test]
    fn test_goto_tab_clears_activity() {
        let mut state = ServerState::new();
        state
            .create_session("s", None, BorderStyle::ZellijStyle, LayoutMode::default())
            .unwrap();
        state
            .create_tab("s", "tab2", LayoutMode::default())
            .unwrap();
        // Give background tab 0 some activity.
        state.record_pane_activity(1, true, Instant::now());
        assert_eq!(
            state.sessions.get("s").unwrap().tabs[0].activity,
            TabActivity::Bell
        );

        // Switching to tab 0 clears its activity.
        state.goto_tab("s", 0).unwrap();
        let sess = state.sessions.get("s").unwrap();
        assert_eq!(sess.tabs[0].activity, TabActivity::None);
        assert!(sess.tabs[0].last_output.is_none());
    }

    #[test]
    fn test_should_promote_to_silent_pure() {
        let base = Instant::now();
        let threshold = Duration::from_secs(3);
        let last = Some(base);

        // Activity older than threshold => promote.
        assert!(should_promote_to_silent(
            TabActivity::Activity,
            last,
            base + Duration::from_secs(4),
            threshold
        ));
        // Activity younger than threshold => no promote.
        assert!(!should_promote_to_silent(
            TabActivity::Activity,
            last,
            base + Duration::from_secs(1),
            threshold
        ));
        // Bell stays Bell regardless of age.
        assert!(!should_promote_to_silent(
            TabActivity::Bell,
            last,
            base + Duration::from_secs(10),
            threshold
        ));
        // None / Silent never promoted.
        assert!(!should_promote_to_silent(
            TabActivity::None,
            last,
            base + Duration::from_secs(10),
            threshold
        ));
        // No last_output => never promoted.
        assert!(!should_promote_to_silent(
            TabActivity::Activity,
            None,
            base + Duration::from_secs(10),
            threshold
        ));
    }

    #[test]
    fn test_promote_silent_tabs_transitions_activity() {
        let mut state = ServerState::new();
        state
            .create_session("s", None, BorderStyle::ZellijStyle, LayoutMode::default())
            .unwrap();
        state
            .create_tab("s", "tab2", LayoutMode::default())
            .unwrap();
        let base = Instant::now();
        // Background tab 0: Activity as of `base`.
        state.record_pane_activity(1, false, base);
        assert_eq!(
            state.sessions.get("s").unwrap().tabs[0].activity,
            TabActivity::Activity
        );

        // Past the threshold, it promotes to Silent and reports the session.
        let affected =
            state.promote_silent_tabs(base + Duration::from_secs(4), Duration::from_secs(3));
        assert_eq!(affected, vec!["s".to_string()]);
        assert_eq!(
            state.sessions.get("s").unwrap().tabs[0].activity,
            TabActivity::Silent
        );

        // Running again is idempotent: nothing changes (empty affected list).
        let affected2 =
            state.promote_silent_tabs(base + Duration::from_secs(8), Duration::from_secs(3));
        assert!(affected2.is_empty());
    }

    #[test]
    fn test_goto_tab_out_of_range() {
        let mut state = ServerState::new();
        state
            .create_session("s", None, BorderStyle::ZellijStyle, LayoutMode::default())
            .unwrap();
        assert!(state.goto_tab("s", 5).is_err());
    }

    #[test]
    fn test_move_session_to_folder() {
        let mut state = ServerState::new();
        state
            .create_session("s", None, BorderStyle::ZellijStyle, LayoutMode::default())
            .unwrap();
        state.move_session("s", Some("new-folder")).unwrap();

        let sess = state.sessions.get("s").unwrap();
        assert_eq!(sess.folder, Some("new-folder".to_string()));

        let folder = state.folders.get("new-folder").unwrap();
        assert!(folder.session_ids.contains(&"s".to_string()));
    }

    #[test]
    fn test_move_session_between_folders() {
        let mut state = ServerState::new();
        state
            .create_session(
                "s",
                Some("old"),
                BorderStyle::ZellijStyle,
                LayoutMode::default(),
            )
            .unwrap();
        state.move_session("s", Some("new")).unwrap();

        let old_folder = state.folders.get("old").unwrap();
        assert!(old_folder.session_ids.is_empty());

        let new_folder = state.folders.get("new").unwrap();
        assert!(new_folder.session_ids.contains(&"s".to_string()));
    }

    #[test]
    fn test_move_session_to_top_level() {
        let mut state = ServerState::new();
        state
            .create_session(
                "s",
                Some("folder"),
                BorderStyle::ZellijStyle,
                LayoutMode::default(),
            )
            .unwrap();
        state.move_session("s", None).unwrap();

        let sess = state.sessions.get("s").unwrap();
        assert!(sess.folder.is_none());

        let folder = state.folders.get("folder").unwrap();
        assert!(folder.session_ids.is_empty());
    }

    #[test]
    fn test_serialization_roundtrip() {
        let mut state = ServerState::new();
        state
            .create_session(
                "s1",
                Some("work"),
                BorderStyle::ZellijStyle,
                LayoutMode::default(),
            )
            .unwrap();
        state
            .create_tab("s1", "tab2", LayoutMode::default())
            .unwrap();
        state
            .create_session("s2", None, BorderStyle::ZellijStyle, LayoutMode::default())
            .unwrap();

        let json = serde_json::to_string(&state).expect("serialize");
        let deserialized: ServerState = serde_json::from_str(&json).expect("deserialize");

        assert_eq!(deserialized.sessions.len(), 2);
        assert!(deserialized.sessions.contains_key("s1"));
        assert!(deserialized.sessions.contains_key("s2"));
        assert!(deserialized.folders.contains_key("work"));
    }

    #[test]
    fn every_session_and_pane_is_in_the_tree_even_with_a_broken_folder() {
        let mut st = ServerState::new();
        let mode = LayoutMode::Grid(GridLayout);
        st.create_session("plain", None, BorderStyle::ZellijStyle, mode.clone())
            .unwrap();
        st.create_session(
            "filed",
            Some("work"),
            BorderStyle::ZellijStyle,
            mode.clone(),
        )
        .unwrap();
        st.create_session("lost", Some("work"), BorderStyle::ZellijStyle, mode.clone())
            .unwrap();
        st.create_session("orphan", Some("gone"), BorderStyle::ZellijStyle, mode)
            .unwrap();
        st.folders
            .get_mut("work")
            .unwrap()
            .session_ids
            .retain(|s| s != "lost");
        st.folders.remove("gone");
        let (folders, unfiled) =
            st.build_session_tree(None, &HashMap::new(), &HashMap::new(), &HashMap::new());
        let listed: Vec<&SessionTreeEntry> = folders
            .iter()
            .flat_map(|f| f.sessions.iter())
            .chain(unfiled.iter())
            .collect();
        let mut names: Vec<&str> = listed.iter().map(|s| s.name.as_str()).collect();
        names.sort();
        assert_eq!(names, vec!["filed", "lost", "orphan", "plain"]);
        let panes: HashSet<PaneId> = listed
            .iter()
            .flat_map(|s| s.tabs.iter())
            .flat_map(|t| t.panes.iter())
            .map(|p| p.id)
            .collect();
        assert_eq!(panes, st.layout_pane_ids());
    }

    #[test]
    fn test_build_session_tree_empty() {
        let state = ServerState::new();
        let counts = HashMap::new();
        let pane_names = HashMap::new();
        let (folders, unfiled) =
            state.build_session_tree(None, &counts, &pane_names, &HashMap::new());
        assert!(folders.is_empty());
        assert!(unfiled.is_empty());
    }

    #[test]
    fn test_build_session_tree_folders_and_unfiled() {
        let mut state = ServerState::new();
        state
            .create_session(
                "proj",
                Some("work"),
                BorderStyle::ZellijStyle,
                LayoutMode::default(),
            )
            .unwrap();
        state
            .create_session(
                "scratch",
                None,
                BorderStyle::ZellijStyle,
                LayoutMode::default(),
            )
            .unwrap();

        let mut counts = HashMap::new();
        counts.insert("proj".to_string(), 2);
        let pane_names = HashMap::new();

        let (folders, unfiled) =
            state.build_session_tree(Some("proj"), &counts, &pane_names, &HashMap::new());
        assert_eq!(folders.len(), 1);
        assert_eq!(folders[0].name, "work");
        assert_eq!(folders[0].sessions.len(), 1);
        assert_eq!(folders[0].sessions[0].name, "proj");
        assert!(folders[0].sessions[0].is_current);
        assert_eq!(folders[0].sessions[0].client_count, 2);

        assert_eq!(unfiled.len(), 1);
        assert_eq!(unfiled[0].name, "scratch");
        assert!(!unfiled[0].is_current);
        assert_eq!(unfiled[0].client_count, 0);
    }

    #[test]
    fn test_build_session_tree_with_tabs_and_panes() {
        let mut state = ServerState::new();
        state
            .create_session("s", None, BorderStyle::ZellijStyle, LayoutMode::default())
            .unwrap();
        state
            .create_tab("s", "tab2", LayoutMode::default())
            .unwrap();

        let counts = HashMap::new();
        let mut pane_names = HashMap::new();
        pane_names.insert(1, "zsh".to_string());
        pane_names.insert(2, "vim".to_string());

        let (_, unfiled) = state.build_session_tree(None, &counts, &pane_names, &HashMap::new());
        assert_eq!(unfiled.len(), 1);
        assert_eq!(unfiled[0].tabs.len(), 2);
        // First tab should have pane with name "zsh"
        assert_eq!(unfiled[0].tabs[0].panes[0].name, "zsh");
    }

    #[test]
    fn test_build_session_tree_custom_pane_name_wins() {
        let mut state = ServerState::new();
        state
            .create_session("s", None, BorderStyle::ZellijStyle, LayoutMode::default())
            .unwrap();

        // Identify the first pane and give it a user-set custom name (as PaneRename does).
        let pane_id = {
            let sess = state.sessions.get_mut("s").unwrap();
            let tab = &mut sess.tabs[0];
            let pane_id = layout::all_pane_ids(&tab.layout)[0];
            assert!(layout::set_pane_custom_name(
                &mut tab.layout,
                pane_id,
                "XYZZY"
            ));
            pane_id
        };

        // Simulate the daemon: start from the auto-detected process name, then
        // apply the custom-name override (mirrors handle_list_session_tree).
        let counts = HashMap::new();
        let mut pane_names = HashMap::new();
        pane_names.insert(pane_id, "zsh".to_string());
        for sess in state.sessions.values() {
            for tab in &sess.tabs {
                for pid in layout::all_pane_ids(&tab.layout) {
                    if let Some(Some(custom)) = layout::get_pane_custom_name(&tab.layout, pid) {
                        pane_names.insert(pid, custom);
                    }
                }
            }
        }

        let (_, unfiled) = state.build_session_tree(None, &counts, &pane_names, &HashMap::new());
        assert_eq!(unfiled.len(), 1);
        // The custom name must win over the auto-detected process name.
        assert_eq!(unfiled[0].tabs[0].panes[0].name, "XYZZY");
    }
}

/// Tests for the **hard popup invariant**: the popup pane is a real PTY that
/// must never be spliced into a tab's `pane_order`, its layout tree, or its
/// `zoomed_pane` -- otherwise `PaneMove*`, `SetMaster`, an automatic rebuild or a
/// stack splice could capture it and it would start taking space in the layout.
///
/// Every case runs `assert_popup_invariant` after the mutation, and each
/// structural mutation is exercised BOTH with the popup visible and with it
/// hidden-but-existing (the pane exists either way, so both states can leak).
///
/// Also home to the wider structural invariant the popup rules are part of
/// (`check_structural_invariant`, which production code debug-asserts on) and to
/// the `Tab` helpers it constrains -- `panes`, `effective_layout`, `focus_pane`
/// and `reconcile_pane_order` -- since they share these fixtures.
#[cfg(test)]
mod popup_invariant_tests {
    use super::*;
    use crate::server::layout::{
        BspLayout, ColumnsLayout, CustomLayout, Direction, GridLayout, MasterLayout,
        MasterPosition, MonocleLayout, RowsLayout,
    };

    const AREA: Rect = Rect {
        x: 0,
        y: 0,
        width: 100,
        height: 30,
    };

    /// A session with `pane_count` real panes in one tab, plus a popup pane whose
    /// id is allocated from the same counter (so an id-confusion bug would show
    /// up as a real collision rather than being masked by a magic id). The popup
    /// belongs to the active first tab.
    fn state_with_popup(pane_count: usize, visible: bool) -> (ServerState, String, PaneId) {
        state_with_popup_on(pane_count, visible, false)
    }

    /// [`state_with_popup`], optionally with the popup on a second tab that is
    /// NOT the active one. The panes under test stay on the active first tab.
    fn state_with_popup_on(
        pane_count: usize,
        visible: bool,
        on_other_tab: bool,
    ) -> (ServerState, String, PaneId) {
        let mut st = ServerState::new();
        let first = st
            .create_session(
                "main",
                None,
                BorderStyle::ZellijStyle,
                LayoutMode::Custom(CustomLayout),
            )
            .expect("create_session");
        // Grow the tab to `pane_count` panes via real splits.
        let mut ids = vec![first];
        for _ in 1..pane_count {
            let new_id = st.next_pane_id();
            let sess = st.sessions.get_mut("main").expect("session");
            let tab = sess.tabs.get_mut(0).expect("tab");
            let focused = tab.focused_pane;
            tab.layout.split_vertical(focused, new_id);
            tab.pane_order.push(new_id);
            tab.focused_pane = new_id;
            ids.push(new_id);
        }
        if on_other_tab {
            st.create_tab("main", "Tab 2", LayoutMode::Bsp(BspLayout))
                .expect("create_tab");
            st.sessions.get_mut("main").expect("session").active_tab = 0;
        }
        // Allocate the popup id AFTER the real panes, as the daemon does.
        let popup = st.next_pane_id();
        let sess = st.sessions.get_mut("main").expect("session");
        let popup_tab = usize::from(on_other_tab);
        sess.tabs[popup_tab].popup_pane = Some(popup);
        sess.tabs[popup_tab].popup_visible = visible;
        assert_popup_invariant(sess, "fixture");
        (st, "main".to_string(), popup)
    }

    fn sess_of<'a>(st: &'a ServerState, name: &str) -> &'a Session {
        st.sessions.get(name).expect("session")
    }

    /// Run `f` against a fresh popup session in BOTH popup states, with the
    /// popup on the active tab and on another tab, asserting the invariant
    /// afterwards each time.
    fn both_states(label: &str, pane_count: usize, mut f: impl FnMut(&mut ServerState, PaneId)) {
        for on_other_tab in [false, true] {
            run_in_both_visibilities(label, pane_count, on_other_tab, &mut f);
        }
    }

    /// [`both_states`] for a mutation that removes tabs, so the popup stays on
    /// the active first tab it is not removed with.
    fn both_states_on_first_tab(
        label: &str,
        pane_count: usize,
        mut f: impl FnMut(&mut ServerState, PaneId),
    ) {
        run_in_both_visibilities(label, pane_count, false, &mut f);
    }

    fn run_in_both_visibilities(
        label: &str,
        pane_count: usize,
        on_other_tab: bool,
        f: &mut impl FnMut(&mut ServerState, PaneId),
    ) {
        for visible in [true, false] {
            let (mut st, name, popup) = state_with_popup_on(pane_count, visible, on_other_tab);
            f(&mut st, popup);
            let ctx = format!("{label} (popup_visible={visible}, on_other_tab={on_other_tab})");
            // The session may have been removed by the mutation (e.g. close_tab
            // on the last tab); only assert while it still exists.
            if let Some(sess) = st.sessions.get(&name) {
                assert_popup_invariant(sess, &ctx);
                assert!(
                    sess.tabs.iter().any(|t| t.popup_pane == Some(popup)),
                    "[{ctx}] popup identity changed"
                );
            }
        }
    }

    // -- The structural command matrix --------------------------------------

    #[test]
    fn pane_move_all_directions_never_capture_the_popup() {
        for dir in [
            FocusDirection::Left,
            FocusDirection::Right,
            FocusDirection::Up,
            FocusDirection::Down,
        ] {
            both_states(&format!("PaneMove {dir:?}"), 3, |st, _popup| {
                let sess = st.sessions.get_mut("main").expect("session");
                let tab = sess.tabs.get_mut(0).expect("tab");
                // Mirrors the daemon's PaneMove* arm: swap with the neighbor, else
                // relocate to the edge.
                if let Some(neighbor) =
                    find_neighbor(&tab.layout, AREA, tab.focused_pane, dir.clone(), 0)
                {
                    tab.swap_focused_with(neighbor, AREA);
                } else if let Some(new_tree) =
                    relocate_pane_to_edge(&tab.layout, tab.focused_pane, dir.clone())
                {
                    tab.layout = new_tree;
                }
            });
        }
    }

    #[test]
    fn pane_focus_all_directions_never_capture_the_popup() {
        for dir in [
            FocusDirection::Left,
            FocusDirection::Right,
            FocusDirection::Up,
            FocusDirection::Down,
        ] {
            both_states(&format!("PaneFocus {dir:?}"), 3, |st, popup| {
                let sess = st.sessions.get_mut("main").expect("session");
                let tab = sess.tabs.get_mut(0).expect("tab");
                if let Some(target) = layout::focus_in_direction(
                    &mut tab.layout,
                    AREA,
                    tab.focused_pane,
                    dir.clone(),
                    0,
                ) {
                    tab.focused_pane = target;
                }
                // Directional focus can never land on the popup: it is not in the
                // tree, so no neighbor search can reach it.
                assert_ne!(tab.focused_pane, popup);
            });
        }
    }

    #[test]
    fn layout_next_in_every_mode_never_captures_the_popup() {
        for mode in [
            LayoutMode::Bsp(BspLayout),
            LayoutMode::Master(MasterLayout::default()),
            LayoutMode::Master(MasterLayout::at(MasterPosition::Left)),
            LayoutMode::Master(MasterLayout::at(MasterPosition::Right)),
            LayoutMode::Monocle(MonocleLayout),
            LayoutMode::Grid(GridLayout),
            LayoutMode::Columns(ColumnsLayout),
            LayoutMode::Rows(RowsLayout),
            LayoutMode::Custom(CustomLayout),
        ] {
            let label = format!("LayoutNext -> {}", mode.name());
            both_states(&label, 4, |st, _popup| {
                let sess = st.sessions.get_mut("main").expect("session");
                let tab = sess.tabs.get_mut(0).expect("tab");
                tab.layout_mode = mode.clone();
                // The rebuild reads `pane_order` -- the exact route by which a
                // leaked popup id would become a real layout leaf.
                tab.rebuild_if_automatic();
            });
        }
    }

    #[test]
    fn set_master_never_promotes_the_popup() {
        both_states("SetMaster", 3, |st, popup| {
            let sess = st.sessions.get_mut("main").expect("session");
            let tab = sess.tabs.get_mut(0).expect("tab");
            tab.layout_mode = LayoutMode::Master(MasterLayout::default());
            if let LayoutMode::Master(ref mut ml) = tab.layout_mode {
                ml.master_pane = Some(tab.focused_pane);
                tab.rebuild_if_automatic();
            }
            assert!(!layout::all_pane_ids(&tab.layout).contains(&popup));
        });
    }

    #[test]
    fn pane_toggle_zoom_never_zooms_the_popup() {
        both_states("PaneToggleZoom", 2, |st, popup| {
            let sess = st.sessions.get_mut("main").expect("session");
            let tab = sess.tabs.get_mut(0).expect("tab");
            tab.zoomed_pane = Some(tab.focused_pane);
            assert_ne!(tab.zoomed_pane, Some(popup));
        });
    }

    #[test]
    fn splits_and_stack_ops_never_capture_the_popup() {
        both_states("PaneSplitVertical", 2, |st, _popup| {
            let new_id = st.next_pane_id();
            let sess = st.sessions.get_mut("main").expect("session");
            let tab = sess.tabs.get_mut(0).expect("tab");
            let focused = tab.focused_pane;
            tab.layout.split_vertical(focused, new_id);
            tab.pane_order.push(new_id);
            tab.focused_pane = new_id;
        });
        both_states("PaneSplitHorizontal", 2, |st, _popup| {
            let new_id = st.next_pane_id();
            let sess = st.sessions.get_mut("main").expect("session");
            let tab = sess.tabs.get_mut(0).expect("tab");
            let focused = tab.focused_pane;
            tab.layout.split_horizontal(focused, new_id);
            tab.pane_order.push(new_id);
            tab.focused_pane = new_id;
        });
        both_states("PaneStackAdd", 2, |st, _popup| {
            let new_id = st.next_pane_id();
            let sess = st.sessions.get_mut("main").expect("session");
            let tab = sess.tabs.get_mut(0).expect("tab");
            let focused = tab.focused_pane;
            tab.layout.add_to_stack(focused, new_id);
            tab.pane_order.push(new_id);
            tab.focused_pane = new_id;
        });
        both_states("PaneStackNext/Prev", 3, |st, popup| {
            let sess = st.sessions.get_mut("main").expect("session");
            let tab = sess.tabs.get_mut(0).expect("tab");
            if let Some(next) = tab.layout.stack_next(tab.focused_pane) {
                tab.focused_pane = next;
            }
            if let Some(prev) = tab.layout.stack_prev(tab.focused_pane) {
                tab.focused_pane = prev;
            }
            assert_ne!(tab.focused_pane, popup);
        });
    }

    #[test]
    fn resize_never_captures_the_popup() {
        both_states("ResizeLeft", 3, |st, _popup| {
            let sess = st.sessions.get_mut("main").expect("session");
            let tab = sess.tabs.get_mut(0).expect("tab");
            tab.layout
                .resize(tab.focused_pane, Direction::Vertical, -0.05);
            tab.layout
                .resize(tab.focused_pane, Direction::Horizontal, 0.05);
        });
    }

    #[test]
    fn pane_close_never_captures_the_popup() {
        both_states("PaneClose", 3, |st, _popup| {
            let sess = st.sessions.get_mut("main").expect("session");
            let tab = sess.tabs.get_mut(0).expect("tab");
            let victim = tab.focused_pane;
            if let Some(nf) = tab.layout.close_pane(victim) {
                tab.pane_order.retain(|&id| id != victim);
                tab.focused_pane = nf;
            }
        });
    }

    #[test]
    fn tab_new_and_tab_close_never_capture_the_popup() {
        both_states("TabNew", 2, |st, _popup| {
            st.create_tab("main", "Tab 2", LayoutMode::Bsp(BspLayout))
                .expect("create_tab");
        });
        both_states_on_first_tab("TabClose (not last)", 2, |st, _popup| {
            st.create_tab("main", "Tab 2", LayoutMode::Bsp(BspLayout))
                .expect("create_tab");
            let (_panes, deleted) = st.close_tab("main", 1).expect("close_tab");
            assert!(!deleted);
        });
    }

    // -- Teardown reclaims the popup PTY ------------------------------------

    #[test]
    fn close_tab_on_last_tab_returns_the_popup_pane() {
        for visible in [true, false] {
            let (mut st, _, popup) = state_with_popup(2, visible);
            let (panes, deleted) = st.close_tab("main", 0).expect("close_tab");
            assert!(deleted, "closing the only tab deletes the session");
            assert!(
                panes.contains(&popup),
                "popup pane {popup} must be reclaimed with the session, got {panes:?}"
            );
            assert!(!st.sessions.contains_key("main"));
        }
    }

    #[test]
    fn delete_session_returns_the_popup_pane() {
        let (mut st, _, popup) = state_with_popup(2, true);
        let panes = st.delete_session("main").expect("delete_session");
        assert!(
            panes.contains(&popup),
            "popup pane {popup} must be reclaimed, got {panes:?}"
        );
    }

    #[test]
    fn a_folder_cannot_be_renamed_to_nothing() {
        let mut state = ServerState::new();
        state.create_folder("work").unwrap();
        assert!(state.rename_folder("work", "").is_err());
        assert!(state.folders.contains_key("work"));
        assert!(!state.folders.contains_key(""));
    }

    #[test]
    fn delete_folder_cascade_returns_every_tabs_popup_pane() {
        let (mut st, _, popup) = state_with_popup_on(2, false, true);
        st.create_folder("work").expect("create_folder");
        st.move_session("main", Some("work")).expect("move_session");
        let deleted = st.delete_folder_cascade("work").expect("cascade");
        let panes: Vec<PaneId> = deleted.into_iter().flat_map(|(_, panes)| panes).collect();
        assert!(
            panes.contains(&popup),
            "a hidden popup on a non-active tab {popup} must be reclaimed, got {panes:?}"
        );
    }

    #[test]
    fn a_new_pane_in_a_tab_with_its_popup_up_takes_no_focus() {
        for visible in [false, true] {
            let (mut st, _, _) = state_with_popup(2, visible);
            let new_id = st.next_pane_id();
            let tab = &mut st.sessions.get_mut("main").unwrap().tabs[0];
            let before = tab.focused_pane;
            tab.zoomed_pane = Some(before);
            tab.pane_order.push(new_id);
            tab.place_auto(new_id);
            tab.focus_new_pane(new_id);
            assert_eq!(tab.zoomed_pane, None, "the zoom is released either way");
            let want = if visible { before } else { new_id };
            assert_eq!(tab.focused_pane, want, "popup visible: {visible}");
        }
    }

    #[test]
    fn a_pane_moved_into_a_tab_with_its_popup_up_takes_no_focus() {
        // The popup is up on tab 1, which is not the active tab, so the move
        // is allowed.
        let (mut st, _, _) = state_with_popup_on(2, true, true);
        let sess = &st.sessions["main"];
        let (target, before) = (sess.tabs[1].id, sess.tabs[1].focused_pane);
        let moved = sess.tabs[0].focused_pane;
        st.move_pane_to_tab(
            "main",
            moved,
            MoveTarget::Tab(target),
            LayoutMode::default(),
        )
        .expect("move");
        let tab = &st.sessions["main"].tabs[1];
        assert!(tab.pane_order.contains(&moved));
        assert_eq!(tab.focused_pane, before);
    }

    // -- The converse: normal panes and the popup don't contaminate ---------

    #[test]
    fn a_regular_pane_never_becomes_the_popup() {
        let (mut st, _, popup) = state_with_popup(3, true);
        let real: Vec<PaneId> = {
            let sess = sess_of(&st, "main");
            sess.tabs[0].pane_order.clone()
        };
        // Every structural op above already ran; re-verify the popup id is
        // disjoint from the real pane set and unchanged by more mutation.
        for id in &real {
            assert_ne!(*id, popup, "real pane {id} collided with the popup id");
        }
        st.create_tab("main", "Tab 2", LayoutMode::Bsp(BspLayout))
            .expect("create_tab");
        let sess = sess_of(&st, "main");
        assert_eq!(sess.tabs[0].popup_pane, Some(popup));
        for tab in &sess.tabs {
            assert!(!tab.pane_order.contains(&popup));
        }
        assert_popup_invariant(sess, "regular pane never becomes the popup");
    }

    #[test]
    fn closing_normal_panes_does_not_disturb_the_popup() {
        let (mut st, _, popup) = state_with_popup(3, true);
        let order = sess_of(&st, "main").tabs[0].pane_order.clone();
        // Close every real pane but the last one.
        for victim in order.iter().take(order.len() - 1) {
            let sess = st.sessions.get_mut("main").expect("session");
            let tab = sess.tabs.get_mut(0).expect("tab");
            if let Some(nf) = tab.layout.close_pane(*victim) {
                tab.pane_order.retain(|id| id != victim);
                tab.focused_pane = nf;
            }
            assert_eq!(
                sess.tabs[0].popup_pane,
                Some(popup),
                "popup lost on pane close"
            );
            assert!(
                sess.tabs[0].popup_visible,
                "popup visibility lost on pane close"
            );
            assert_popup_invariant(sess, "closing normal panes");
        }
    }

    // -- Popup state behavior -----------------------------------------------

    #[test]
    fn input_target_is_the_popup_only_while_visible() {
        let (mut st, _, popup) = state_with_popup(2, true);
        let focused = sess_of(&st, "main").tabs[0].focused_pane;
        assert_eq!(sess_of(&st, "main").input_target(), Some(popup));

        // Hiding returns input to EXACTLY the pane that had it -- the whole point
        // of not touching `tab.focused_pane`.
        st.sessions.get_mut("main").expect("session").tabs[0].popup_visible = false;
        assert_eq!(sess_of(&st, "main").input_target(), Some(focused));

        // Visible but with no pane yet (never toggled) falls back too.
        let sess = st.sessions.get_mut("main").expect("session");
        sess.tabs[0].popup_visible = true;
        sess.tabs[0].popup_pane = None;
        assert_eq!(sess_of(&st, "main").input_target(), Some(focused));
    }

    #[test]
    fn take_popup_clears_both_fields() {
        let (mut st, _, popup) = state_with_popup(2, true);
        let sess = st.sessions.get_mut("main").expect("session");
        assert_eq!(sess.tabs[0].take_popup(), Some(popup));
        assert_eq!(sess.tabs[0].popup_pane, None);
        assert!(!sess.tabs[0].popup_visible);
        assert_eq!(sess.tabs[0].take_popup(), None, "second take is a no-op");
    }

    #[test]
    fn popup_state_is_never_persisted() {
        let (st, _, _) = state_with_popup(2, true);
        let json = serde_json::to_string(&st).expect("serialize");
        assert!(
            !json.contains("popup"),
            "popup state must not be persisted (PTYs don't survive a restart): {json}"
        );
        let back: ServerState = serde_json::from_str(&json).expect("deserialize");
        let sess = back.sessions.get("main").expect("session");
        assert_eq!(sess.tabs[0].popup_pane, None);
        assert!(!sess.tabs[0].popup_visible);
    }
    // -- One popup per tab ----------------------------------------------------

    /// `state_with_popup` with a second tab holding its own popup. Tab 0 is
    /// active. Returns the state and the two popup ids.
    fn state_with_two_popups(visible0: bool, visible1: bool) -> (ServerState, PaneId, PaneId) {
        let (mut st, _, first) = state_with_popup(2, visible0);
        st.create_tab("main", "Tab 2", LayoutMode::Bsp(BspLayout))
            .expect("create_tab");
        let second = st.next_pane_id();
        let sess = st.sessions.get_mut("main").expect("session");
        sess.tabs[1].popup_pane = Some(second);
        sess.tabs[1].popup_visible = visible1;
        sess.active_tab = 0;
        assert_popup_invariant(sess, "two popups");
        (st, first, second)
    }

    #[test]
    fn each_tab_holds_its_own_distinct_popup() {
        let (st, first, second) = state_with_two_popups(true, true);
        assert_ne!(first, second);
        let sess = sess_of(&st, "main");
        assert_eq!(sess.tabs[0].popup_pane, Some(first));
        assert_eq!(sess.tabs[1].popup_pane, Some(second));
        assert_eq!(st.session_of_pane(first), Some("main"));
        assert_eq!(st.session_of_pane(second), Some("main"));
    }

    #[test]
    fn input_target_follows_the_active_tab() {
        let (mut st, first, second) = state_with_two_popups(true, true);
        let tab1_focus = sess_of(&st, "main").tabs[1].focused_pane;
        assert_eq!(sess_of(&st, "main").input_target(), Some(first));
        st.goto_tab("main", 1).expect("goto_tab");
        assert_eq!(sess_of(&st, "main").input_target(), Some(second));

        // A tab whose popup is hidden returns input to its own focused pane.
        st.sessions.get_mut("main").expect("session").tabs[1].popup_visible = false;
        assert_eq!(sess_of(&st, "main").input_target(), Some(tab1_focus));

        // Coming back to the first tab finds its popup still up.
        st.goto_tab("main", 0).expect("goto_tab");
        assert_eq!(sess_of(&st, "main").input_target(), Some(first));
        assert_eq!(sess_of(&st, "main").visible_popup(), Some(first));
    }

    #[test]
    fn a_popup_on_another_tab_does_not_own_input_here() {
        let (st, _, _) = state_with_two_popups(false, true);
        let sess = sess_of(&st, "main");
        assert_eq!(sess.visible_popup(), None);
        assert_eq!(sess.input_target(), Some(sess.tabs[0].focused_pane));
    }

    #[test]
    fn take_popup_on_one_tab_leaves_the_other_alone() {
        let (mut st, first, second) = state_with_two_popups(true, true);
        let sess = st.sessions.get_mut("main").expect("session");
        assert_eq!(sess.tabs[1].take_popup(), Some(second));
        assert_eq!(sess.tabs[0].popup_pane, Some(first));
        assert!(sess.tabs[0].popup_visible);
    }

    #[test]
    fn close_tab_reaps_that_tabs_popup_even_when_hidden() {
        for visible in [true, false] {
            let (mut st, first, second) = state_with_two_popups(true, visible);
            // The hidden or visible popup of the non-active tab goes with it.
            let (panes, deleted) = st.close_tab("main", 1).expect("close_tab");
            assert!(!deleted);
            assert!(
                panes.contains(&second),
                "popup {second} not reaped: {panes:?}"
            );
            assert!(!panes.contains(&first), "the other tab's popup was reaped");
            assert_eq!(sess_of(&st, "main").tabs[0].popup_pane, Some(first));
        }
    }

    #[test]
    fn closing_the_last_tab_reaps_every_remaining_popup() {
        let (mut st, first, second) = state_with_two_popups(false, false);
        let (panes, deleted) = st.close_tab("main", 0).expect("close_tab");
        assert!(!deleted);
        assert!(panes.contains(&first));
        let (panes, deleted) = st.close_tab("main", 0).expect("close_tab");
        assert!(deleted);
        assert!(panes.contains(&second), "got {panes:?}");
    }

    #[test]
    fn delete_session_reaps_every_tabs_popup() {
        let (mut st, first, second) = state_with_two_popups(false, true);
        let panes = st.delete_session("main").expect("delete_session");
        assert!(panes.contains(&first), "got {panes:?}");
        assert!(panes.contains(&second), "got {panes:?}");
    }

    #[test]
    fn plan_move_refuses_only_while_the_active_tabs_popup_is_visible() {
        let (st, _, _) = state_with_two_popups(true, true);
        let pane = sess_of(&st, "main").tabs[0].pane_order[0];
        assert_eq!(
            st.check_move_pane_to_tab("main", pane, &MoveTarget::NewTab.into()),
            Err(MoveRefused::PopupVisible)
        );

        // A visible popup on another tab leaves this tab's panes movable.
        let (st, _, _) = state_with_two_popups(false, true);
        let pane = sess_of(&st, "main").tabs[0].pane_order[0];
        assert_eq!(
            st.check_move_pane_to_tab("main", pane, &MoveTarget::NewTab.into()),
            Ok(())
        );
    }

    #[test]
    fn plan_move_refuses_a_pane_that_is_any_tabs_popup() {
        let (st, first, second) = state_with_two_popups(false, false);
        for popup in [first, second] {
            assert_eq!(
                st.check_move_pane_to_tab("main", popup, &MoveTarget::NewTab.into()),
                Err(MoveRefused::PaneNotInAnyTab),
                "popup {popup} must never be moved"
            );
        }
    }

    #[test]
    fn moving_the_last_pane_out_of_a_tab_hands_back_its_popup() {
        let (mut st, _, second) = state_with_two_popups(false, false);
        // Tab 1 holds one pane; move it to tab 0, which empties tab 1.
        let lone = sess_of(&st, "main").tabs[1].pane_order[0];
        let tab0 = sess_of(&st, "main").tabs[0].id;
        let moved = st
            .move_pane_to_tab("main", lone, MoveTarget::Tab(tab0), LayoutMode::default())
            .expect("move");
        assert_eq!(moved.source_tab_popup, Some(second));
        assert_eq!(sess_of(&st, "main").tabs.len(), 1);
    }

    #[test]
    fn the_invariant_catches_a_popup_leaked_into_a_sibling_tab() {
        let (mut st, first, second) = state_with_two_popups(false, false);
        // Tab 1's popup spliced into tab 0's pane order and tree.
        let sess = st.sessions.get_mut("main").expect("session");
        let focused = sess.tabs[0].focused_pane;
        sess.tabs[0].layout.add_to_stack(focused, second);
        sess.tabs[0].pane_order.push(second);
        let err = check_structural_invariant(sess).expect_err("leak must be caught");
        assert!(err.contains(&format!("popup pane {second}")), "{err}");

        // And the converse: tab 0's popup in tab 1.
        let (mut st, first_again, _) = state_with_two_popups(false, false);
        let sess = st.sessions.get_mut("main").expect("session");
        sess.tabs[1].pane_order.push(first_again);
        let err = check_structural_invariant(sess).expect_err("leak must be caught");
        assert!(err.contains(&format!("popup pane {first_again}")), "{err}");
        let _ = first;
    }

    #[test]
    fn move_tab_keeps_the_popup_with_its_tab() {
        let (mut st, first, second) = state_with_two_popups(true, false);
        st.move_tab("main", 0, 1).expect("move_tab");
        let sess = sess_of(&st, "main");
        assert_eq!(sess.tabs[1].popup_pane, Some(first));
        assert!(sess.tabs[1].popup_visible);
        assert_eq!(sess.tabs[0].popup_pane, Some(second));
        assert!(!sess.tabs[0].popup_visible);
        assert_popup_invariant(sess, "move_tab");
    }

    #[test]
    fn the_session_tree_and_agent_lists_exclude_every_popup() {
        let (st, first, second) = state_with_two_popups(true, true);
        for sess in st.sessions.values() {
            for tab in &sess.tabs {
                let in_tree = layout::all_pane_ids(&tab.layout);
                assert!(!in_tree.contains(&first) && !in_tree.contains(&second));
                assert!(!tab.panes().contains(&first) && !tab.panes().contains(&second));
            }
        }
        let (folders, unfiled) = st.build_session_tree(
            Some("main"),
            &HashMap::new(),
            &HashMap::new(),
            &HashMap::new(),
        );
        let listed: Vec<PaneId> = folders
            .iter()
            .flat_map(|f| f.sessions.iter())
            .chain(unfiled.iter())
            .flat_map(|s| s.tabs.iter())
            .flat_map(|t| t.panes.iter())
            .map(|p| p.id)
            .collect();
        assert!(!listed.is_empty());
        assert!(
            !listed.contains(&first) && !listed.contains(&second),
            "popups must not appear in the session tree: {listed:?}"
        );
    }

    // -- The structural invariant, in production -----------------------------
    //
    // `check_structural_invariant` is compiled into release builds (guarded by
    // `debug_check_invariant`), so these assert on the production function
    // rather than on a test-only mirror of it.

    #[test]
    fn invariant_accepts_a_healthy_session_with_a_popup() {
        for visible in [true, false] {
            let (st, name, _popup) = state_with_popup(3, visible);
            assert!(
                check_structural_invariant(sess_of(&st, &name)).is_ok(),
                "the popup pane must never trip the invariant (visible={visible})"
            );
        }
    }

    #[test]
    fn invariant_catches_a_pane_missing_from_the_tree() {
        let (mut st, name, _popup) = state_with_popup(2, false);
        st.sessions.get_mut(&name).expect("session").tabs[0]
            .pane_order
            .push(4242);
        let err = check_structural_invariant(sess_of(&st, &name)).expect_err("must be caught");
        assert!(err.contains("disagree"), "{err}");
    }

    #[test]
    fn invariant_catches_a_pane_missing_from_pane_order() {
        let (mut st, name, _popup) = state_with_popup(2, false);
        let tab = &mut st.sessions.get_mut(&name).expect("session").tabs[0];
        let orphan = tab.pane_order.pop().expect("a pane to orphan");
        let err = check_structural_invariant(sess_of(&st, &name)).expect_err("must be caught");
        assert!(err.contains("disagree"), "orphan {orphan}: {err}");
    }

    #[test]
    fn invariant_catches_a_duplicate_in_pane_order() {
        let (mut st, name, _popup) = state_with_popup(2, false);
        let tab = &mut st.sessions.get_mut(&name).expect("session").tabs[0];
        let dup = tab.pane_order[0];
        tab.pane_order.push(dup);
        let err = check_structural_invariant(sess_of(&st, &name)).expect_err("must be caught");
        assert!(err.contains("duplicates"), "{err}");
    }

    #[test]
    fn invariant_catches_the_popup_leaking_into_the_layout() {
        let (mut st, name, popup) = state_with_popup(2, true);
        let tab = &mut st.sessions.get_mut(&name).expect("session").tabs[0];
        let focused = tab.focused_pane;
        tab.layout.add_to_stack(focused, popup);
        tab.pane_order.push(popup);
        let err = check_structural_invariant(sess_of(&st, &name)).expect_err("must be caught");
        assert!(err.contains("leaked"), "{err}");
    }

    #[test]
    fn invariant_catches_a_stale_zoomed_pane() {
        let (mut st, name, _popup) = state_with_popup(2, false);
        st.sessions.get_mut(&name).expect("session").tabs[0].zoomed_pane = Some(9999);
        let err = check_structural_invariant(sess_of(&st, &name)).expect_err("must be caught");
        assert!(err.contains("zoomed_pane"), "{err}");
    }

    fn monocle_of_three() -> (ServerState, String) {
        let (mut st, name, _popup) = state_with_popup(3, false);
        let tab = &mut st.sessions.get_mut(&name).expect("session").tabs[0];
        tab.layout_mode = LayoutMode::Monocle(MonocleLayout);
        tab.rebuild_if_automatic();
        (st, name)
    }

    #[test]
    fn focus_pane_shows_the_focused_pane_of_a_monocle_stack() {
        let (mut st, name) = monocle_of_three();
        let tab = &mut st.sessions.get_mut(&name).expect("session").tabs[0];
        let first = tab.pane_order[0];
        assert_ne!(tab.focused_pane, first, "fixture focuses the last pane");

        tab.focus_pane(first);

        assert_eq!(layout::active_pane_ids(&tab.layout), vec![first]);
        assert_popup_invariant(sess_of(&st, &name), "after focus_pane");
    }

    #[test]
    fn invariant_catches_a_focused_pane_hidden_in_its_stack() {
        let (mut st, name) = monocle_of_three();
        let tab = &mut st.sessions.get_mut(&name).expect("session").tabs[0];
        tab.focused_pane = tab.pane_order[0];
        let err = check_structural_invariant(sess_of(&st, &name)).expect_err("must be caught");
        assert!(err.contains("hidden in its stack"), "{err}");
    }

    #[test]
    fn reconcile_shows_a_restored_focused_pane_hidden_in_its_stack() {
        let (mut st, name) = monocle_of_three();
        let tab = &mut st.sessions.get_mut(&name).expect("session").tabs[0];
        let first = tab.pane_order[0];
        tab.focused_pane = first;

        tab.reconcile_pane_order();

        assert_eq!(layout::active_pane_ids(&tab.layout), vec![first]);
        assert_popup_invariant(sess_of(&st, &name), "after reconcile");
    }

    #[test]
    fn invariant_catches_the_popup_as_zoomed_pane() {
        let (mut st, name, popup) = state_with_popup(2, true);
        st.sessions.get_mut(&name).expect("session").tabs[0].zoomed_pane = Some(popup);
        let err = check_structural_invariant(sess_of(&st, &name)).expect_err("must be caught");
        assert!(err.contains("zoomed_pane"), "{err}");
    }

    #[test]
    fn reconcile_pane_order_repairs_a_deserialized_tab() {
        let (mut st, name, _popup) = state_with_popup(3, false);
        let tab = &mut st.sessions.get_mut(&name).expect("session").tabs[0];
        // The shape an old snapshot restores as: a full tree, no `pane_order`.
        let tree = layout::all_pane_ids(&tab.layout);
        tab.pane_order.clear();
        tab.zoomed_pane = Some(4242);
        tab.reconcile_pane_order();
        assert_eq!(tab.pane_order, tree, "pane_order rebuilt from the tree");
        assert_eq!(tab.zoomed_pane, None, "the stale zoom id is dropped");
        assert!(check_structural_invariant(sess_of(&st, &name)).is_ok());
    }

    #[test]
    fn reconcile_pane_order_drops_orphans_and_keeps_order() {
        let (mut st, name, _popup) = state_with_popup(3, false);
        let tab = &mut st.sessions.get_mut(&name).expect("session").tabs[0];
        let tree = layout::all_pane_ids(&tab.layout);
        let kept: Vec<PaneId> = tab.pane_order.iter().rev().copied().collect();
        tab.pane_order = kept.clone();
        tab.pane_order.push(4242); // not in the tree
        tab.reconcile_pane_order();
        assert_eq!(tab.pane_order, kept, "existing order is preserved");
        assert!(!tab.pane_order.contains(&4242), "orphans are dropped");
        assert_eq!(
            tab.pane_order.len(),
            tree.len(),
            "every tree pane is present"
        );
    }

    // -- Zoom: `zoomed_pane` is an id, and it is honoured --------------------

    #[test]
    fn effective_layout_is_the_real_tree_when_not_zoomed() {
        let (st, name, _popup) = state_with_popup(3, false);
        let tab = &sess_of(&st, &name).tabs[0];
        let effective = tab.effective_layout();
        assert_eq!(
            layout::all_pane_ids(&effective),
            layout::all_pane_ids(&tab.layout)
        );
    }

    #[test]
    fn effective_layout_honours_the_recorded_zoom_id_not_the_focus() {
        let (mut st, name, _popup) = state_with_popup(3, false);
        let tab = &mut st.sessions.get_mut(&name).expect("session").tabs[0];
        let panes = layout::all_pane_ids(&tab.layout);
        let (zoomed, other) = (panes[0], panes[2]);
        tab.zoomed_pane = Some(zoomed);
        // A focus change that did NOT go through `focus_pane` must not silently
        // redirect the zoom to a different pane.
        tab.focused_pane = other;
        assert_eq!(
            layout::all_pane_ids(&tab.effective_layout()),
            vec![zoomed],
            "the zoom shows the pane it names"
        );
    }

    #[test]
    fn toggle_zoom_takes_and_releases_a_zoom_outside_monocle() {
        let (mut st, name, _popup) = state_with_popup(3, false);
        let tab = &mut st.sessions.get_mut(&name).expect("session").tabs[0];
        let focused = tab.focused_pane;

        assert!(
            tab.toggle_zoom(ZoomMode::Fullscreen),
            "taking a zoom changes the state"
        );
        assert_eq!(tab.zoomed_pane, Some(focused));
        assert!(
            tab.toggle_zoom(ZoomMode::Fullscreen),
            "releasing it changes the state too"
        );
        assert_eq!(tab.zoomed_pane, None);
    }

    #[test]
    fn toggle_zoom_refuses_to_take_a_zoom_in_monocle() {
        let (mut st, name, _popup) = state_with_popup(3, false);
        let tab = &mut st.sessions.get_mut(&name).expect("session").tabs[0];
        tab.layout_mode = LayoutMode::Monocle(MonocleLayout);

        assert!(
            !tab.toggle_zoom(ZoomMode::Fullscreen),
            "Monocle is already fullscreen"
        );
        assert_eq!(tab.zoomed_pane, None, "no redundant zoom is taken");
    }

    #[test]
    fn toggle_zoom_always_releases_a_zoom_even_in_monocle() {
        // The wedge: a tab zoomed in another mode, then cycled into Monocle.
        // `effective_layout` obeys `zoomed_pane` over the mode, so refusing the
        // release would strand every attached client on the one pane -- and both
        // fields persist, so a save/restore would carry the trap forward.
        let (mut st, name, _popup) = state_with_popup(3, false);
        let tab = &mut st.sessions.get_mut(&name).expect("session").tabs[0];
        let zoomed = tab.focused_pane;
        tab.toggle_zoom(ZoomMode::Fullscreen);
        tab.layout_mode = LayoutMode::Monocle(MonocleLayout);
        assert_eq!(layout::all_pane_ids(&tab.effective_layout()), vec![zoomed]);

        assert!(
            tab.toggle_zoom(ZoomMode::Fullscreen),
            "the release is never refused"
        );
        assert_eq!(tab.zoomed_pane, None);
        assert_eq!(
            layout::all_pane_ids(&tab.effective_layout()).len(),
            3,
            "the whole tab is reachable again"
        );
        assert!(check_structural_invariant(sess_of(&st, &name)).is_ok());
    }

    #[test]
    fn focus_pane_carries_an_active_zoom_and_is_inert_without_one() {
        let (mut st, name, _popup) = state_with_popup(3, false);
        let tab = &mut st.sessions.get_mut(&name).expect("session").tabs[0];
        let panes = layout::all_pane_ids(&tab.layout);
        let (first, last) = (panes[0], panes[2]);

        tab.focus_pane(last);
        assert_eq!(tab.focused_pane, last);
        assert_eq!(tab.zoomed_pane, None, "no zoom is created out of thin air");

        tab.zoomed_pane = Some(last);
        tab.focus_pane(first);
        assert_eq!(tab.focused_pane, first);
        assert_eq!(
            tab.zoomed_pane,
            Some(first),
            "the zoom follows focus, so the id never goes stale"
        );
        assert_eq!(layout::all_pane_ids(&tab.effective_layout()), vec![first]);
        assert!(check_structural_invariant(sess_of(&st, &name)).is_ok());
    }

    #[test]
    fn a_float_zoom_leaves_the_layout_tree_whole() {
        let (mut st, name, _popup) = state_with_popup(3, false);
        let tab = &mut st.sessions.get_mut(&name).expect("session").tabs[0];
        let focused = tab.focused_pane;

        assert!(tab.toggle_zoom(ZoomMode::Float));
        assert_eq!(tab.zoomed_pane, Some(focused));
        assert_eq!(tab.float_zoomed(), Some(focused));
        assert_eq!(
            layout::all_pane_ids(&tab.effective_layout()),
            layout::all_pane_ids(&tab.layout),
            "the floated pane keeps its slot, and so does every other pane"
        );
    }

    #[test]
    fn a_fullscreen_zoom_is_not_a_float_zoom() {
        let (mut st, name, _popup) = state_with_popup(3, false);
        let tab = &mut st.sessions.get_mut(&name).expect("session").tabs[0];
        assert!(tab.toggle_zoom(ZoomMode::Fullscreen));
        assert_eq!(tab.float_zoomed(), None);
        assert_eq!(layout::all_pane_ids(&tab.effective_layout()).len(), 1);
    }

    #[test]
    fn either_toggle_releases_a_zoom_of_either_mode() {
        for taken in [ZoomMode::Fullscreen, ZoomMode::Float] {
            for released_by in [ZoomMode::Fullscreen, ZoomMode::Float] {
                let (mut st, name, _popup) = state_with_popup(3, false);
                let tab = &mut st.sessions.get_mut(&name).expect("session").tabs[0];
                assert!(tab.toggle_zoom(taken));
                assert!(tab.toggle_zoom(released_by), "{taken:?} / {released_by:?}");
                assert_eq!(tab.zoomed_pane, None, "{taken:?} / {released_by:?}");
                assert_eq!(tab.float_zoomed(), None, "{taken:?} / {released_by:?}");
            }
        }
    }

    #[test]
    fn a_float_zoom_can_be_taken_in_monocle() {
        // A fullscreen zoom there is redundant; a float is a different picture.
        let (mut st, name, _popup) = state_with_popup(3, false);
        let tab = &mut st.sessions.get_mut(&name).expect("session").tabs[0];
        tab.layout_mode = LayoutMode::Monocle(MonocleLayout);
        assert!(tab.toggle_zoom(ZoomMode::Float));
        assert_eq!(tab.float_zoomed(), Some(tab.focused_pane));
    }

    #[test]
    fn only_automatic_monocle_keeps_the_tab_strip() {
        use StackStyle::{Rows, Tabs};
        let (mut st, name) = monocle_of_three();
        let tab = &mut st.sessions.get_mut(&name).expect("session").tabs[0];
        assert_eq!(tab.stack_style(Rows), Tabs);
        assert!(tab.toggle_zoom(ZoomMode::Float));
        assert_eq!(tab.stack_style(Rows), Tabs, "a float over it");

        tab.layout_mode = LayoutMode::Custom(CustomLayout);
        assert_eq!(tab.stack_style(Rows), Rows, "the same tree in Custom");
        assert_eq!(tab.stack_style(Tabs), Tabs);
    }

    #[test]
    fn retaking_a_zoom_in_the_other_mode_starts_clean() {
        let (mut st, name, _popup) = state_with_popup(3, false);
        let tab = &mut st.sessions.get_mut(&name).expect("session").tabs[0];
        tab.toggle_zoom(ZoomMode::Float);
        tab.toggle_zoom(ZoomMode::Float);
        assert!(tab.toggle_zoom(ZoomMode::Fullscreen));
        assert_eq!(tab.float_zoomed(), None, "no float state leaks across");
        assert_eq!(layout::all_pane_ids(&tab.effective_layout()).len(), 1);
    }

    #[test]
    fn focus_pane_carries_a_float_zoom_and_keeps_it_a_float() {
        let (mut st, name, _popup) = state_with_popup(3, false);
        let tab = &mut st.sessions.get_mut(&name).expect("session").tabs[0];
        let panes = layout::all_pane_ids(&tab.layout);
        tab.toggle_zoom(ZoomMode::Float);
        tab.focus_pane(panes[2]);
        assert_eq!(tab.float_zoomed(), Some(panes[2]));
        assert!(check_structural_invariant(sess_of(&st, &name)).is_ok());
    }

    #[test]
    fn taking_a_float_zoom_closes_the_popup_in_the_same_step() {
        let (mut st, name, _popup) = state_with_popup(2, true);
        let tab = &mut st.sessions.get_mut(&name).expect("session").tabs[0];
        tab.popup_visible = true;
        assert!(tab.toggle_zoom(ZoomMode::Float));
        assert!(!tab.popup_visible);
        assert!(check_structural_invariant(sess_of(&st, &name)).is_ok());
    }

    #[test]
    fn taking_a_fullscreen_zoom_leaves_the_popup_up() {
        let (mut st, name, _popup) = state_with_popup(2, true);
        let tab = &mut st.sessions.get_mut(&name).expect("session").tabs[0];
        tab.popup_visible = true;
        assert!(tab.toggle_zoom(ZoomMode::Fullscreen));
        assert!(tab.popup_visible);
    }

    #[test]
    fn invariant_catches_a_float_zoom_with_the_popup_up() {
        let (mut st, name, _popup) = state_with_popup(2, true);
        let tab = &mut st.sessions.get_mut(&name).expect("session").tabs[0];
        tab.toggle_zoom(ZoomMode::Float);
        tab.popup_visible = true;
        let err = check_structural_invariant(sess_of(&st, &name)).expect_err("violation");
        assert!(err.contains("float zoom"), "{err}");
    }

    #[test]
    fn a_fullscreen_zoom_may_share_the_tab_with_the_popup() {
        let (mut st, name, _popup) = state_with_popup(2, true);
        let tab = &mut st.sessions.get_mut(&name).expect("session").tabs[0];
        tab.toggle_zoom(ZoomMode::Fullscreen);
        tab.popup_visible = true;
        assert!(check_structural_invariant(sess_of(&st, &name)).is_ok());
    }

    #[test]
    fn a_tab_saved_before_zoom_modes_restores_as_a_fullscreen_zoom() {
        let (mut st, name, _popup) = state_with_popup(2, false);
        let tab = &mut st.sessions.get_mut(&name).expect("session").tabs[0];
        tab.zoomed_pane = Some(tab.focused_pane);
        let mut json: serde_json::Value = serde_json::to_value(&*tab).expect("serialize");
        json.as_object_mut().expect("object").remove("zoom_mode");
        let restored: Tab = serde_json::from_value(json).expect("deserialize");
        assert_eq!(restored.zoom_mode, ZoomMode::Fullscreen);
        assert_eq!(restored.float_zoomed(), None);
    }

    #[test]
    fn a_float_zoom_survives_a_save_and_restore() {
        let (mut st, name, _popup) = state_with_popup(2, false);
        let tab = &mut st.sessions.get_mut(&name).expect("session").tabs[0];
        tab.toggle_zoom(ZoomMode::Float);
        let json = serde_json::to_string(&*tab).expect("serialize");
        let restored: Tab = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(restored.float_zoomed(), Some(tab.focused_pane));
    }

    #[test]
    fn panes_accessor_agrees_with_the_layout_tree() {
        let (st, name, _popup) = state_with_popup(3, true);
        let tab = &sess_of(&st, &name).tabs[0];
        let mut from_tree = layout::all_pane_ids(&tab.layout);
        let mut from_accessor = tab.panes().to_vec();
        from_tree.sort_unstable();
        from_accessor.sort_unstable();
        assert_eq!(from_accessor, from_tree);
        assert!(
            !tab.panes()
                .contains(&sess_of(&st, &name).tabs[0].popup_pane.expect("popup")),
            "the popup is in neither side"
        );
    }
}

#[cfg(test)]
mod move_pane_to_tab_tests {
    use super::*;
    use crate::server::layout::{BspLayout, CustomLayout, MonocleLayout};

    /// One session, `main`, whose tabs hold the given pane counts. Every tab
    /// uses its own layout mode; panes are added the way `PaneNew` adds them.
    fn state_with_tabs(tabs: &[(usize, LayoutMode)]) -> (ServerState, Vec<Vec<PaneId>>) {
        let (st, mut ids) = state_with_sessions(&[("main", tabs)]);
        (st, ids.remove(0))
    }

    /// [`state_with_tabs`] for several sessions, created in order, each with
    /// its first tab active.
    fn state_with_sessions(
        sessions: &[(&str, &[(usize, LayoutMode)])],
    ) -> (ServerState, Vec<Vec<Vec<PaneId>>>) {
        let mut st = ServerState::new();
        let mut all = Vec::new();
        for (name, tabs) in sessions {
            let (first_count, first_mode) = &tabs[0];
            let first = st
                .create_session(name, None, BorderStyle::ZellijStyle, first_mode.clone())
                .expect("create_session");
            let mut ids = vec![grow_tab(&mut st, name, 0, first, *first_count)];
            for (i, (count, mode)) in tabs.iter().enumerate().skip(1) {
                let seed = st
                    .create_tab(name, &format!("Tab {}", i + 1), mode.clone())
                    .expect("create_tab");
                ids.push(grow_tab(&mut st, name, i, seed, *count));
            }
            let sess = st.sessions.get_mut(*name).expect("session");
            sess.active_tab = 0;
            assert_popup_invariant(sess, "fixture");
            all.push(ids);
        }
        (st, all)
    }

    fn grow_tab(
        st: &mut ServerState,
        session: &str,
        idx: usize,
        seed: PaneId,
        count: usize,
    ) -> Vec<PaneId> {
        let mut ids = vec![seed];
        for _ in 1..count {
            let new_id = st.next_pane_id();
            let tab = &mut st.sessions.get_mut(session).expect("session").tabs[idx];
            let focused = tab.focused_pane;
            tab.pane_order.push(new_id);
            if tab.layout_mode.is_automatic() {
                tab.layout = tab.layout_mode.build_tree(&tab.pane_order, new_id);
            } else {
                tab.layout.split_vertical(focused, new_id);
            }
            tab.focused_pane = new_id;
            ids.push(new_id);
        }
        ids
    }

    fn at(session: &str, target_idx: usize) -> MoveOutcome {
        MoveOutcome {
            target_session: session.to_owned(),
            target_idx,
            source_removed: None,
            source_tab_popup: None,
        }
    }

    fn to(target: MoveTarget, session: &str) -> MoveRequest {
        MoveRequest {
            target,
            session: Some(session.to_owned()),
        }
    }

    fn sess(st: &ServerState) -> &Session {
        st.sessions.get("main").expect("session")
    }

    fn tab_id(st: &ServerState, idx: usize) -> TabId {
        sess(st).tabs[idx].id
    }

    fn sess_named<'a>(st: &'a ServerState, name: &str) -> &'a Session {
        st.sessions.get(name).expect("session")
    }

    fn tab_id_in(st: &ServerState, session: &str, idx: usize) -> TabId {
        sess_named(st, session).tabs[idx].id
    }

    fn snapshot(st: &ServerState) -> String {
        snapshot_of(st, "main")
    }

    fn snapshot_of(st: &ServerState, name: &str) -> String {
        let s = sess_named(st, name);
        format!(
            "{}|{}|{:?}|{:?}",
            serde_json::to_string(s).expect("serialize"),
            s.active_tab,
            s.tabs.iter().map(|t| t.popup_visible).collect::<Vec<_>>(),
            s.tabs.iter().map(|t| t.activity).collect::<Vec<_>>()
        )
    }

    fn custom() -> LayoutMode {
        LayoutMode::Custom(CustomLayout)
    }

    fn bsp() -> LayoutMode {
        LayoutMode::Bsp(BspLayout)
    }

    #[test]
    fn automatic_rebuilds_keep_custom_names() {
        let mut tab = Tab::with_pane(1, "Tab 1", 1, bsp());
        layout::set_pane_custom_name(&mut tab.layout, 1, "mine");
        layout::set_pane_name(&mut tab.layout, 1, "mine");

        tab.pane_order.push(2);
        assert!(tab.place_auto(2));
        assert_eq!(
            layout::get_pane_custom_name(&tab.layout, 1),
            Some(Some("mine".to_string()))
        );
        assert_eq!(layout::get_pane_custom_name(&tab.layout, 2), Some(None));

        tab.layout_mode = LayoutMode::Master(MasterLayout::default());
        tab.rebuild_if_automatic();
        assert_eq!(
            layout::get_pane_custom_name(&tab.layout, 1),
            Some(Some("mine".to_string()))
        );
        assert_eq!(
            layout::get_pane_name(&tab.layout, 1).as_deref(),
            Some("mine")
        );
    }

    #[test]
    fn a_zoomed_pane_keeps_its_names() {
        let mut tab = Tab::with_pane(1, "Tab 1", 1, bsp());
        tab.pane_order.push(2);
        assert!(tab.place_auto(2));
        layout::set_pane_custom_name(&mut tab.layout, 2, "mine");
        layout::set_pane_name(&mut tab.layout, 2, "mine");
        tab.zoomed_pane = Some(2);

        let zoomed = tab.effective_layout();
        assert_eq!(layout::all_pane_ids(&zoomed), vec![2]);
        assert_eq!(
            layout::get_pane_custom_name(&zoomed, 2),
            Some(Some("mine".to_string()))
        );
        assert_eq!(layout::get_pane_name(&zoomed, 2).as_deref(), Some("mine"));
    }

    #[test]
    fn replace_layout_prefers_live_names() {
        let mut tab = Tab::with_pane(1, "Tab 1", 1, custom());
        tab.pane_order.push(2);
        assert!(tab.place_auto(2));
        let mut stale = tab.layout.clone();
        layout::set_pane_custom_name(&mut stale, 1, "old");
        layout::set_pane_custom_name(&mut tab.layout, 2, "new");

        tab.replace_layout(stale);

        assert_eq!(layout::get_pane_custom_name(&tab.layout, 1), Some(None));
        assert_eq!(
            layout::get_pane_custom_name(&tab.layout, 2),
            Some(Some("new".to_string()))
        );
    }

    fn sorted(mut v: Vec<PaneId>) -> Vec<PaneId> {
        v.sort_unstable();
        v
    }

    #[test]
    fn move_pane_to_tab_into_an_automatic_tab_appends_and_rebuilds() {
        let (mut st, ids) = state_with_tabs(&[(2, custom()), (1, bsp())]);
        let (a, b, c) = (ids[0][0], ids[0][1], ids[1][0]);
        let target = tab_id(&st, 1);

        let idx = st.move_pane_to_tab("main", b, MoveTarget::Tab(target), LayoutMode::default());

        assert_eq!(idx, Ok(at("main", 1)));
        let s = sess(&st);
        assert_eq!(s.active_tab, 1);
        assert_eq!(s.tabs[0].pane_order, vec![a]);
        assert_eq!(s.tabs[0].focused_pane, a, "focus moves to the survivor");
        assert_eq!(s.tabs[1].pane_order, vec![c, b]);
        assert_eq!(s.tabs[1].focused_pane, b, "focus follows the pane");
        let expected = bsp().build_tree(&[c, b], b);
        assert_eq!(
            format!("{:?}", s.tabs[1].layout),
            format!("{expected:?}"),
            "an automatic target is rebuilt from pane_order"
        );
        assert_popup_invariant(s, "into automatic");
    }

    #[test]
    fn move_pane_to_tab_into_a_custom_tab_splits_its_focused_pane_vertically() {
        let (mut st, ids) = state_with_tabs(&[(2, custom()), (1, custom())]);
        let (b, c) = (ids[0][1], ids[1][0]);
        let target = tab_id(&st, 1);

        assert_eq!(
            st.move_pane_to_tab("main", b, MoveTarget::Tab(target), LayoutMode::default()),
            Ok(at("main", 1))
        );

        let tab = &sess(&st).tabs[1];
        match &tab.layout {
            LayoutNode::Split {
                direction,
                first,
                second,
                ..
            } => {
                assert_eq!(*direction, Direction::Vertical);
                assert_eq!(layout::all_pane_ids(first), vec![c]);
                assert_eq!(layout::all_pane_ids(second), vec![b]);
            }
            other => panic!("expected a vertical split, got {other:?}"),
        }
        assert!(matches!(tab.layout_mode, LayoutMode::Custom(_)));
        assert_eq!(tab.focused_pane, b);
        assert_popup_invariant(sess(&st), "into custom");
    }

    #[test]
    fn move_pane_to_tab_new_tab_is_built_as_tab_new_would_build_it() {
        let (mut st, ids) = state_with_tabs(&[(2, custom())]);
        let (a, b) = (ids[0][0], ids[0][1]);
        let source = tab_id(&st, 0);

        assert_eq!(
            st.move_pane_to_tab("main", b, MoveTarget::NewTab, LayoutMode::default()),
            Ok(at("main", 1))
        );

        let s = sess(&st);
        assert_eq!(s.tabs.len(), 2);
        assert_eq!(s.active_tab, 1);
        assert_eq!(s.tabs[0].pane_order, vec![a]);
        let new = &s.tabs[1];
        assert_eq!(new.name, "Tab 2");
        assert_ne!(new.id, source);
        assert!(matches!(new.layout_mode, LayoutMode::Bsp(_)));
        assert_eq!(new.pane_order, vec![b]);
        assert_eq!(layout::all_pane_ids(&new.layout), vec![b]);
        assert_eq!(new.focused_pane, b);
        assert_eq!(new.zoomed_pane, None);
        assert_popup_invariant(s, "new tab");
    }

    #[test]
    fn move_pane_to_tab_new_tab_mints_an_id_no_existing_tab_has() {
        let (mut st, ids) = state_with_tabs(&[(2, custom()), (1, bsp())]);
        let existing: Vec<TabId> = sess(&st).tabs.iter().map(|t| t.id).collect();
        assert_eq!(
            st.move_pane_to_tab("main", ids[0][1], MoveTarget::NewTab, LayoutMode::default()),
            Ok(at("main", 2))
        );
        assert!(!existing.contains(&sess(&st).tabs[2].id));
    }

    #[test]
    fn move_pane_to_tab_new_tab_is_named_from_the_count_before_the_source_goes() {
        let (mut st, ids) = state_with_tabs(&[(1, custom()), (1, bsp())]);
        let (a, b) = (ids[0][0], ids[1][0]);

        assert_eq!(
            st.move_pane_to_tab("main", a, MoveTarget::NewTab, LayoutMode::default()),
            Ok(at("main", 1))
        );

        let s = sess(&st);
        assert_eq!(s.tabs.len(), 2, "the emptied source tab is removed");
        assert_eq!(s.tabs[0].pane_order, vec![b]);
        assert_eq!(s.tabs[1].pane_order, vec![a]);
        assert_eq!(s.tabs[1].name, "Tab 3");
        assert_eq!(s.active_tab, 1);
        assert_popup_invariant(s, "new tab from emptied source");
    }

    fn two_sessions() -> (ServerState, Vec<Vec<Vec<PaneId>>>) {
        state_with_sessions(&[
            ("main", &[(2, bsp()), (1, bsp()), (1, bsp())]),
            ("other", &[(1, bsp())]),
        ])
    }

    #[test]
    fn move_tab_to_session_keeps_the_tabs_id_panes_and_focus() {
        let (mut st, ids) = two_sessions();
        let id = sess_named(&st, "main").tabs[0].id;
        let focused = sess_named(&st, "main").tabs[0].focused_pane;

        let moved = st.move_tab_to_session(id, "main", "other", false).unwrap();

        assert_eq!(moved.panes, ids[0][0]);
        assert!(!moved.source_removed);
        assert_eq!(sess_named(&st, "main").tabs.len(), 2);
        let other = sess_named(&st, "other");
        assert_eq!(other.tabs.len(), 2);
        assert_eq!(other.tabs[1].id, id);
        assert_eq!(other.tabs[1].pane_order, ids[0][0]);
        assert_eq!(other.tabs[1].focused_pane, focused);
        assert_eq!(
            other.active_tab, 0,
            "the target keeps showing what it showed"
        );
    }

    #[test]
    fn move_tab_to_session_activates_the_tab_when_asked() {
        let (mut st, _) = two_sessions();
        let id = sess_named(&st, "main").tabs[1].id;
        st.move_tab_to_session(id, "main", "other", true).unwrap();
        assert_eq!(sess_named(&st, "other").active_tab, 1);
    }

    #[test]
    fn move_tab_to_session_keeps_the_sources_active_tab_on_the_same_tab() {
        let (mut st, _) = two_sessions();
        st.sessions.get_mut("main").unwrap().active_tab = 2;
        let active = sess_named(&st, "main").tabs[2].id;
        let id = sess_named(&st, "main").tabs[0].id;
        st.move_tab_to_session(id, "main", "other", false).unwrap();
        let main = sess_named(&st, "main");
        assert_eq!(main.tabs[main.active_tab].id, active);
    }

    #[test]
    fn move_tab_to_session_clamps_a_source_that_lost_its_last_active_tab() {
        let (mut st, _) = two_sessions();
        st.sessions.get_mut("main").unwrap().active_tab = 2;
        let id = sess_named(&st, "main").tabs[2].id;
        st.move_tab_to_session(id, "main", "other", true).unwrap();
        assert_eq!(sess_named(&st, "main").active_tab, 1);
    }

    #[test]
    fn move_tab_to_session_removes_an_emptied_source_and_its_folder_entry() {
        let (mut st, _) = state_with_sessions(&[("main", &[(1, bsp())]), ("other", &[(1, bsp())])]);
        st.create_folder("work").unwrap();
        st.move_session("main", Some("work")).unwrap();
        let id = sess_named(&st, "main").tabs[0].id;

        let moved = st.move_tab_to_session(id, "main", "other", true).unwrap();

        assert!(moved.source_removed);
        assert!(!st.sessions.contains_key("main"));
        assert!(st.folders["work"].session_ids.is_empty());
    }

    #[test]
    fn move_tab_to_session_takes_a_hidden_popup_with_it() {
        let (mut st, _) = two_sessions();
        let popup = st.next_pane_id();
        st.sessions.get_mut("main").unwrap().tabs[1].popup_pane = Some(popup);
        let id = sess_named(&st, "main").tabs[1].id;
        let moved = st.move_tab_to_session(id, "main", "other", false).unwrap();
        assert!(moved.panes.contains(&popup));
        assert_eq!(sess_named(&st, "other").tabs[1].popup_pane, Some(popup));
    }

    #[test]
    fn move_tab_to_session_refusals_change_nothing() {
        let (mut st, _) = two_sessions();
        let id = sess_named(&st, "main").tabs[0].id;
        let there = sess_named(&st, "other").tabs[0].id;
        let popup = st.next_pane_id();
        {
            let s = st.sessions.get_mut("main").unwrap();
            s.tabs[0].popup_pane = Some(popup);
            s.tabs[0].popup_visible = true;
        }
        let before = (snapshot(&st), snapshot_of(&st, "other"));
        for (tab, from, to, why) in [
            (id, "main", "ghost", MoveRefused::NoSession),
            (id, "ghost", "other", MoveRefused::NoSession),
            (id, "main", "main", MoveRefused::TargetIsSourceSession),
            (9_999, "main", "other", MoveRefused::TargetNotFound),
            (there, "main", "other", MoveRefused::TargetSessionMismatch),
            (id, "main", "other", MoveRefused::PopupVisible),
        ] {
            assert_eq!(
                st.move_tab_to_session(tab, from, to, true),
                Err(why),
                "{tab} {from} -> {to}"
            );
            assert_eq!((snapshot(&st), snapshot_of(&st, "other")), before);
        }
    }

    #[test]
    fn move_pane_to_tab_emptied_source_before_target_is_removed() {
        let (mut st, ids) = state_with_tabs(&[(1, custom()), (1, bsp()), (1, bsp())]);
        let (a, c) = (ids[0][0], ids[2][0]);
        let target = tab_id(&st, 2);

        assert_eq!(
            st.move_pane_to_tab("main", a, MoveTarget::Tab(target), LayoutMode::default()),
            Ok(at("main", 1))
        );

        let s = sess(&st);
        assert_eq!(s.tabs.len(), 2);
        assert_eq!(
            s.active_tab, 1,
            "target index shifts down past the removed source"
        );
        assert_eq!(s.tabs[1].id, target);
        assert_eq!(s.tabs[1].pane_order, vec![c, a]);
        assert_popup_invariant(s, "source before target");
    }

    #[test]
    fn move_pane_to_tab_emptied_source_after_target_is_removed() {
        let (mut st, ids) = state_with_tabs(&[(1, bsp()), (1, bsp()), (1, custom())]);
        let (a, c) = (ids[0][0], ids[2][0]);
        st.sessions.get_mut("main").expect("session").active_tab = 2;
        let target = tab_id(&st, 0);

        assert_eq!(
            st.move_pane_to_tab("main", c, MoveTarget::Tab(target), LayoutMode::default()),
            Ok(at("main", 0))
        );

        let s = sess(&st);
        assert_eq!(s.tabs.len(), 2);
        assert_eq!(s.active_tab, 0);
        assert_eq!(s.tabs[0].id, target);
        assert_eq!(s.tabs[0].pane_order, vec![a, c]);
        assert_popup_invariant(s, "source after target");
    }

    #[test]
    fn move_pane_to_tab_moves_a_pane_out_of_a_background_tab() {
        let (mut st, ids) = state_with_tabs(&[(1, bsp()), (2, bsp())]);
        let (a, d) = (ids[0][0], ids[1][1]);
        let target = tab_id(&st, 0);

        assert_eq!(
            st.move_pane_to_tab("main", d, MoveTarget::Tab(target), LayoutMode::default()),
            Ok(at("main", 0))
        );
        let s = sess(&st);
        assert_eq!(s.tabs[0].pane_order, vec![a, d]);
        assert_eq!(s.tabs[1].pane_order, vec![ids[1][0]]);
        assert_popup_invariant(s, "background source");
    }

    #[test]
    fn move_pane_to_tab_keeps_the_source_focus_when_another_pane_moves() {
        let (mut st, ids) = state_with_tabs(&[(3, custom()), (1, bsp())]);
        let (a, c) = (ids[0][0], ids[0][2]);
        let target = tab_id(&st, 1);
        assert_eq!(sess(&st).tabs[0].focused_pane, c);

        assert_eq!(
            st.move_pane_to_tab("main", a, MoveTarget::Tab(target), LayoutMode::default()),
            Ok(at("main", 1))
        );
        assert_eq!(sess(&st).tabs[0].focused_pane, c);
    }

    #[test]
    fn move_pane_to_tab_rebuilds_an_automatic_source() {
        let (mut st, ids) = state_with_tabs(&[(3, bsp()), (1, bsp())]);
        let (a, b, c) = (ids[0][0], ids[0][1], ids[0][2]);
        let target = tab_id(&st, 1);

        assert_eq!(
            st.move_pane_to_tab("main", c, MoveTarget::Tab(target), LayoutMode::default()),
            Ok(at("main", 1))
        );
        let src = &sess(&st).tabs[0];
        assert_eq!(src.pane_order, vec![a, b]);
        let expected = bsp().build_tree(&[a, b], src.focused_pane);
        assert_eq!(format!("{:?}", src.layout), format!("{expected:?}"));
    }

    #[test]
    fn move_pane_to_tab_clears_the_zoom_of_the_moved_pane_on_the_source() {
        let (mut st, ids) = state_with_tabs(&[(2, custom()), (1, bsp())]);
        let b = ids[0][1];
        st.sessions.get_mut("main").expect("session").tabs[0].zoomed_pane = Some(b);
        let target = tab_id(&st, 1);

        assert_eq!(
            st.move_pane_to_tab("main", b, MoveTarget::Tab(target), LayoutMode::default()),
            Ok(at("main", 1))
        );
        assert_eq!(sess(&st).tabs[0].zoomed_pane, None);
        assert_popup_invariant(sess(&st), "source zoom");
    }

    #[test]
    fn move_pane_to_tab_clears_the_zoom_of_the_target() {
        let (mut st, ids) = state_with_tabs(&[(2, custom()), (2, bsp())]);
        let b = ids[0][1];
        let zoomed = ids[1][0];
        st.sessions.get_mut("main").expect("session").tabs[1].zoomed_pane = Some(zoomed);
        let target = tab_id(&st, 1);

        assert_eq!(
            st.move_pane_to_tab("main", b, MoveTarget::Tab(target), LayoutMode::default()),
            Ok(at("main", 1))
        );
        assert_eq!(sess(&st).tabs[1].zoomed_pane, None);
    }

    #[test]
    fn move_pane_to_tab_clears_the_target_activity_as_goto_tab_does() {
        let (mut st, ids) = state_with_tabs(&[(2, custom()), (1, bsp())]);
        {
            let t = &mut st.sessions.get_mut("main").expect("session").tabs[1];
            t.activity = TabActivity::Bell;
            t.last_output = Some(Instant::now());
        }
        let target = tab_id(&st, 1);

        assert_eq!(
            st.move_pane_to_tab(
                "main",
                ids[0][1],
                MoveTarget::Tab(target),
                LayoutMode::default()
            ),
            Ok(at("main", 1))
        );
        let t = &sess(&st).tabs[1];
        assert_eq!(t.activity, TabActivity::None);
        assert_eq!(t.last_output, None);
    }

    #[test]
    fn move_pane_to_tab_carries_the_custom_name_into_a_custom_target() {
        let (mut st, ids) = state_with_tabs(&[(2, custom()), (1, custom())]);
        let b = ids[0][1];
        layout::set_pane_custom_name(
            &mut st.sessions.get_mut("main").expect("session").tabs[0].layout,
            b,
            "logs",
        );
        let target = tab_id(&st, 1);

        assert_eq!(
            st.move_pane_to_tab("main", b, MoveTarget::Tab(target), LayoutMode::default()),
            Ok(at("main", 1))
        );
        assert_eq!(
            layout::get_pane_custom_name(&sess(&st).tabs[1].layout, b),
            Some(Some("logs".to_string()))
        );
    }

    #[test]
    fn move_pane_to_tab_carries_the_custom_name_into_an_automatic_target() {
        let (mut st, ids) =
            state_with_tabs(&[(2, custom()), (2, LayoutMode::Monocle(MonocleLayout))]);
        let b = ids[0][1];
        layout::set_pane_custom_name(
            &mut st.sessions.get_mut("main").expect("session").tabs[0].layout,
            b,
            "logs",
        );
        let target = tab_id(&st, 1);

        assert_eq!(
            st.move_pane_to_tab("main", b, MoveTarget::Tab(target), LayoutMode::default()),
            Ok(at("main", 1))
        );
        assert_eq!(
            layout::get_pane_custom_name(&sess(&st).tabs[1].layout, b),
            Some(Some("logs".to_string()))
        );
    }

    #[test]
    fn move_pane_to_tab_carries_the_custom_name_into_a_new_tab() {
        let (mut st, ids) = state_with_tabs(&[(2, custom())]);
        let b = ids[0][1];
        layout::set_pane_custom_name(
            &mut st.sessions.get_mut("main").expect("session").tabs[0].layout,
            b,
            "logs",
        );

        assert_eq!(
            st.move_pane_to_tab("main", b, MoveTarget::NewTab, LayoutMode::default()),
            Ok(at("main", 1))
        );
        assert_eq!(
            layout::get_pane_custom_name(&sess(&st).tabs[1].layout, b),
            Some(Some("logs".to_string()))
        );
    }

    #[test]
    fn move_pane_to_tab_refuses_a_stale_tab_id_without_changing_anything() {
        let (mut st, ids) = state_with_tabs(&[(2, custom()), (1, bsp())]);
        let stale = sess(&st).tabs.iter().map(|t| t.id).max().expect("tabs") + 100;
        let before = snapshot(&st);

        assert_eq!(
            st.move_pane_to_tab(
                "main",
                ids[0][1],
                MoveTarget::Tab(stale),
                LayoutMode::default()
            ),
            Err(MoveRefused::TargetNotFound)
        );
        assert_eq!(snapshot(&st), before);
    }

    #[test]
    fn move_pane_to_tab_refuses_the_sole_pane_of_the_sole_tab_to_a_new_tab() {
        let (mut st, ids) = state_with_tabs(&[(1, custom())]);
        let before = snapshot(&st);

        assert_eq!(
            st.move_pane_to_tab("main", ids[0][0], MoveTarget::NewTab, LayoutMode::default()),
            Err(MoveRefused::SolePaneInSoleTab)
        );
        assert_eq!(snapshot(&st), before);
    }

    #[test]
    fn move_pane_to_tab_refuses_the_source_tab_as_target() {
        let (mut st, ids) = state_with_tabs(&[(2, custom()), (1, bsp())]);
        let source = tab_id(&st, 0);
        let before = snapshot(&st);

        assert_eq!(
            st.move_pane_to_tab(
                "main",
                ids[0][1],
                MoveTarget::Tab(source),
                LayoutMode::default()
            ),
            Err(MoveRefused::TargetIsSourceTab)
        );
        assert_eq!(snapshot(&st), before);
    }

    #[test]
    fn move_pane_to_tab_refuses_while_the_popup_is_visible() {
        let (mut st, ids) = state_with_tabs(&[(2, custom()), (1, bsp())]);
        let popup = st.next_pane_id();
        {
            let s = st.sessions.get_mut("main").expect("session");
            s.tabs[0].popup_pane = Some(popup);
            s.tabs[0].popup_visible = true;
        }
        let target = tab_id(&st, 1);
        let before = snapshot(&st);

        assert_eq!(
            st.move_pane_to_tab(
                "main",
                ids[0][1],
                MoveTarget::Tab(target),
                LayoutMode::default()
            ),
            Err(MoveRefused::PopupVisible)
        );
        assert_eq!(snapshot(&st), before);
    }

    #[test]
    fn move_pane_to_tab_never_moves_the_popup_pane() {
        let (mut st, _ids) = state_with_tabs(&[(2, custom()), (1, bsp())]);
        let popup = st.next_pane_id();
        st.sessions.get_mut("main").expect("session").tabs[0].popup_pane = Some(popup);
        let target = tab_id(&st, 1);
        let before = snapshot(&st);

        for t in [MoveTarget::Tab(target), MoveTarget::NewTab] {
            assert_eq!(
                st.move_pane_to_tab("main", popup, t, LayoutMode::default()),
                Err(MoveRefused::PaneNotInAnyTab)
            );
        }
        assert_eq!(snapshot(&st), before);
        assert_popup_invariant(sess(&st), "popup never moved");
    }

    #[test]
    fn move_pane_to_tab_refuses_an_unknown_session() {
        let (mut st, ids) = state_with_tabs(&[(2, custom())]);
        assert_eq!(
            st.move_pane_to_tab("nope", ids[0][1], MoveTarget::NewTab, LayoutMode::default()),
            Err(MoveRefused::NoSession)
        );
    }

    #[test]
    fn move_pane_to_tab_refuses_a_custom_target_whose_focus_is_not_in_its_tree() {
        let (mut st, ids) = state_with_tabs(&[(2, custom()), (1, custom())]);
        st.sessions.get_mut("main").expect("session").tabs[1].focused_pane = 9999;
        let target = tab_id(&st, 1);
        let before = snapshot(&st);

        assert_eq!(
            st.move_pane_to_tab(
                "main",
                ids[0][1],
                MoveTarget::Tab(target),
                LayoutMode::default()
            ),
            Err(MoveRefused::TargetLayoutMissingFocus)
        );
        assert_eq!(
            snapshot(&st),
            before,
            "a refused move must not detach the pane"
        );
    }

    #[test]
    fn move_pane_to_tab_keeps_every_pane_in_exactly_one_tab() {
        let (mut st, ids) = state_with_tabs(&[(3, bsp()), (2, custom()), (1, bsp())]);
        let all: Vec<PaneId> = sorted(ids.concat());
        let t2 = tab_id(&st, 2);
        let t1 = tab_id(&st, 1);
        assert!(st
            .move_pane_to_tab(
                "main",
                ids[0][0],
                MoveTarget::Tab(t2),
                LayoutMode::default()
            )
            .is_ok());
        assert!(st
            .move_pane_to_tab("main", ids[1][1], MoveTarget::NewTab, LayoutMode::default())
            .is_ok());
        assert!(st
            .move_pane_to_tab(
                "main",
                ids[2][0],
                MoveTarget::Tab(t1),
                LayoutMode::default()
            )
            .is_ok());

        let s = sess(&st);
        assert_popup_invariant(s, "sequence");
        let owned = sorted(s.tabs.iter().flat_map(|t| t.pane_order.clone()).collect());
        assert_eq!(owned, all);
    }

    #[test]
    fn into_another_sessions_tab_appends_and_activates_it() {
        let (mut st, ids) = state_with_sessions(&[
            ("main", &[(2, custom()), (1, bsp())]),
            ("other", &[(1, bsp()), (1, bsp())]),
        ]);
        let (a, b) = (ids[0][0][0], ids[0][0][1]);
        let (d1, d2) = (ids[1][0][0], ids[1][1][0]);
        let target = tab_id_in(&st, "other", 1);
        {
            let main = st.sessions.get_mut("main").expect("main");
            layout::set_pane_custom_name(&mut main.tabs[0].layout, b, "logs");
            layout::set_pane_name(&mut main.tabs[0].layout, b, "logs");
            main.tabs[0].zoomed_pane = Some(b);
        }
        st.sessions.get_mut("other").expect("other").tabs[1].zoomed_pane = Some(d2);

        assert_eq!(
            st.move_pane_to_tab(
                "main",
                b,
                to(MoveTarget::Tab(target), "other"),
                LayoutMode::default()
            ),
            Ok(at("other", 1))
        );

        let main = sess_named(&st, "main");
        assert_eq!(main.tabs.len(), 2);
        assert_eq!(main.active_tab, 0, "the source keeps its active tab");
        assert_eq!(main.tabs[0].pane_order, vec![a]);
        assert_eq!(main.tabs[0].focused_pane, a);
        assert_eq!(main.tabs[0].zoomed_pane, None);
        let other = sess_named(&st, "other");
        assert_eq!(other.active_tab, 1, "the target becomes the active tab");
        assert_eq!(other.tabs[0].pane_order, vec![d1]);
        let tab = &other.tabs[1];
        assert_eq!(tab.id, target);
        assert_eq!(tab.pane_order, vec![d2, b]);
        assert_eq!(tab.focused_pane, b, "focus follows the pane");
        assert_eq!(tab.zoomed_pane, None);
        assert_eq!(
            layout::get_pane_name(&tab.layout, b).as_deref(),
            Some("logs")
        );
        assert_eq!(
            layout::get_pane_custom_name(&tab.layout, b),
            Some(Some("logs".to_string()))
        );
        assert_popup_invariant(main, "cross source");
        assert_popup_invariant(other, "cross target");
    }

    #[test]
    fn into_a_new_tab_of_another_session_names_it_from_that_sessions_count() {
        let (mut st, ids) = state_with_sessions(&[
            ("main", &[(2, custom()), (1, bsp()), (1, bsp())]),
            ("other", &[(1, bsp())]),
        ]);
        let b = ids[0][0][1];
        let existing: Vec<TabId> = st
            .sessions
            .values()
            .flat_map(|s| s.tabs.iter().map(|t| t.id))
            .collect();

        assert_eq!(
            st.move_pane_to_tab(
                "main",
                b,
                to(MoveTarget::NewTab, "other"),
                LayoutMode::default()
            ),
            Ok(at("other", 1))
        );

        assert_eq!(sess_named(&st, "main").tabs.len(), 3);
        let other = sess_named(&st, "other");
        assert_eq!(other.tabs.len(), 2);
        assert_eq!(other.active_tab, 1);
        let new = &other.tabs[1];
        assert_eq!(new.name, "Tab 2", "counted from the target, not the source");
        assert!(!existing.contains(&new.id));
        assert!(matches!(new.layout_mode, LayoutMode::Bsp(_)));
        assert_eq!(new.pane_order, vec![b]);
        assert_eq!(new.focused_pane, b);
        assert_popup_invariant(other, "new tab in another session");
    }

    #[test]
    fn last_pane_out_of_a_session_removes_it_and_its_folder_entry_and_yields_its_popup() {
        let (mut st, ids) =
            state_with_sessions(&[("main", &[(1, custom())]), ("other", &[(1, bsp())])]);
        let (a, d) = (ids[0][0][0], ids[1][0][0]);
        st.create_folder("work").expect("folder");
        for name in ["main", "other"] {
            st.sessions.get_mut(name).expect("session").folder = Some("work".to_string());
            st.folders
                .get_mut("work")
                .expect("work")
                .session_ids
                .push(name.to_string());
        }
        let popup = st.next_pane_id();
        st.sessions.get_mut("main").expect("main").tabs[0].popup_pane = Some(popup);
        let target = tab_id_in(&st, "other", 0);

        let moved = st
            .move_pane_to_tab(
                "main",
                a,
                to(MoveTarget::Tab(target), "other"),
                LayoutMode::default(),
            )
            .expect("move");

        assert_eq!(moved.target_session, "other");
        assert_eq!(moved.target_idx, 0);
        assert_eq!(moved.source_removed, Some(vec![popup]));
        assert!(!st.sessions.contains_key("main"));
        assert_eq!(st.folders["work"].session_ids, vec!["other".to_string()]);
        let other = sess_named(&st, "other");
        assert_eq!(other.tabs[0].pane_order, vec![d, a]);
        assert_eq!(other.tabs[0].focused_pane, a);
    }

    #[test]
    fn last_pane_to_a_new_tab_in_the_source_is_still_refused() {
        let (mut st, ids) =
            state_with_sessions(&[("main", &[(1, custom())]), ("other", &[(1, bsp())])]);
        let a = ids[0][0][0];
        let (main_before, other_before) = (snapshot_of(&st, "main"), snapshot_of(&st, "other"));

        for request in [MoveTarget::NewTab.into(), to(MoveTarget::NewTab, "main")] {
            assert_eq!(
                st.move_pane_to_tab("main", a, request, LayoutMode::default()),
                Err(MoveRefused::SolePaneInSoleTab)
            );
        }
        assert_eq!(snapshot_of(&st, "main"), main_before);
        assert_eq!(snapshot_of(&st, "other"), other_before);

        let moved = st
            .move_pane_to_tab(
                "main",
                a,
                to(MoveTarget::NewTab, "other"),
                LayoutMode::default(),
            )
            .expect("a new tab in another session is a real move");
        assert_eq!(moved.source_removed, Some(vec![]));
        assert!(!st.sessions.contains_key("main"));
        assert_eq!(sess_named(&st, "other").tabs[1].pane_order, vec![a]);
    }

    #[test]
    fn a_tab_id_not_in_the_named_session_is_refused() {
        let (mut st, ids) = state_with_sessions(&[
            ("main", &[(2, custom()), (1, bsp())]),
            ("other", &[(1, bsp())]),
        ]);
        let b = ids[0][0][1];
        let in_main = tab_id_in(&st, "main", 1);
        let in_other = tab_id_in(&st, "other", 0);
        let (main_before, other_before) = (snapshot_of(&st, "main"), snapshot_of(&st, "other"));

        for request in [
            to(MoveTarget::Tab(in_main), "other"),
            to(MoveTarget::Tab(in_other), "main"),
        ] {
            assert_eq!(
                st.move_pane_to_tab("main", b, request, LayoutMode::default()),
                Err(MoveRefused::TargetSessionMismatch)
            );
        }
        assert_eq!(snapshot_of(&st, "main"), main_before);
        assert_eq!(snapshot_of(&st, "other"), other_before);
    }

    #[test]
    fn an_unknown_target_session_is_refused() {
        let (mut st, ids) =
            state_with_sessions(&[("main", &[(2, custom())]), ("other", &[(1, bsp())])]);
        let b = ids[0][0][1];
        let in_other = tab_id_in(&st, "other", 0);
        let (main_before, other_before) = (snapshot_of(&st, "main"), snapshot_of(&st, "other"));

        for request in [
            to(MoveTarget::NewTab, "nope"),
            to(MoveTarget::Tab(in_other), "nope"),
        ] {
            assert_eq!(
                st.move_pane_to_tab("main", b, request, LayoutMode::default()),
                Err(MoveRefused::NoSession)
            );
        }
        assert_eq!(snapshot_of(&st, "main"), main_before);
        assert_eq!(snapshot_of(&st, "other"), other_before);
        assert_eq!(st.sessions.len(), 2);
    }

    #[test]
    fn a_refused_cross_move_changes_neither_session() {
        let (mut st, ids) = state_with_sessions(&[
            ("main", &[(2, custom()), (1, bsp())]),
            ("other", &[(1, bsp()), (1, custom())]),
        ]);
        let b = ids[0][0][1];
        let stale = st
            .sessions
            .values()
            .flat_map(|s| s.tabs.iter().map(|t| t.id))
            .max()
            .expect("tabs")
            + 100;
        let source = tab_id_in(&st, "main", 0);
        let other_custom = tab_id_in(&st, "other", 1);
        st.sessions.get_mut("other").expect("other").tabs[1].focused_pane = 9999;
        let popup = st.next_pane_id();
        st.sessions.get_mut("main").expect("main").tabs[0].popup_pane = Some(popup);

        let cases = [
            (
                to(MoveTarget::Tab(stale), "other"),
                MoveRefused::TargetNotFound,
            ),
            (
                to(MoveTarget::Tab(source), "main"),
                MoveRefused::TargetIsSourceTab,
            ),
            (
                to(MoveTarget::Tab(other_custom), "other"),
                MoveRefused::TargetLayoutMissingFocus,
            ),
        ];
        let (main_before, other_before) = (snapshot_of(&st, "main"), snapshot_of(&st, "other"));
        for (request, why) in cases {
            assert_eq!(
                st.move_pane_to_tab("main", b, request, LayoutMode::default()),
                Err(why)
            );
            assert_eq!(snapshot_of(&st, "main"), main_before);
            assert_eq!(snapshot_of(&st, "other"), other_before);
        }

        st.sessions.get_mut("main").expect("main").tabs[0].popup_visible = true;
        let (main_before, other_before) = (snapshot_of(&st, "main"), snapshot_of(&st, "other"));
        assert_eq!(
            st.move_pane_to_tab(
                "main",
                b,
                to(MoveTarget::NewTab, "other"),
                LayoutMode::default()
            ),
            Err(MoveRefused::PopupVisible)
        );
        assert_eq!(snapshot_of(&st, "main"), main_before);
        assert_eq!(snapshot_of(&st, "other"), other_before);
    }

    #[test]
    fn a_visible_popup_in_the_target_session_does_not_block() {
        let (mut st, ids) =
            state_with_sessions(&[("main", &[(2, custom())]), ("other", &[(1, bsp())])]);
        let b = ids[0][0][1];
        let popup = st.next_pane_id();
        {
            let other = st.sessions.get_mut("other").expect("other");
            other.tabs[0].popup_pane = Some(popup);
            other.tabs[0].popup_visible = true;
        }

        assert_eq!(
            st.move_pane_to_tab(
                "main",
                b,
                to(MoveTarget::NewTab, "other"),
                LayoutMode::default()
            ),
            Ok(at("other", 1))
        );
    }

    #[test]
    fn emptied_source_tab_leaves_the_source_sessions_active_tab_valid() {
        let (mut st, ids) = state_with_sessions(&[
            ("main", &[(1, bsp()), (1, bsp()), (1, bsp())]),
            ("other", &[(1, bsp())]),
        ]);
        let active = tab_id_in(&st, "main", 1);
        st.sessions.get_mut("main").expect("main").active_tab = 1;
        let target = tab_id_in(&st, "other", 0);
        st.move_pane_to_tab(
            "main",
            ids[0][0][0],
            to(MoveTarget::Tab(target), "other"),
            LayoutMode::default(),
        )
        .expect("move");
        let main = sess_named(&st, "main");
        assert_eq!(main.tabs.len(), 2);
        assert!(main.active_tab < main.tabs.len());
        assert_eq!(main.active_tab, 0);
        assert_eq!(
            main.tabs[main.active_tab].id, active,
            "removing a tab before the active one keeps the same tab active"
        );

        let (mut st, ids) = state_with_sessions(&[
            ("main", &[(1, bsp()), (1, bsp())]),
            ("other", &[(1, bsp())]),
        ]);
        let survivor = tab_id_in(&st, "main", 0);
        {
            let main = st.sessions.get_mut("main").expect("main");
            main.active_tab = 1;
            main.tabs[0].activity = TabActivity::Activity;
        }
        let target = tab_id_in(&st, "other", 0);
        st.move_pane_to_tab(
            "main",
            ids[0][1][0],
            to(MoveTarget::Tab(target), "other"),
            LayoutMode::default(),
        )
        .expect("move");
        let main = sess_named(&st, "main");
        assert_eq!(main.tabs.len(), 1);
        assert!(main.active_tab < main.tabs.len());
        assert_eq!(
            main.tabs[main.active_tab].id, survivor,
            "removing the last, active tab clamps to the new last tab"
        );
        assert_eq!(main.tabs[0].activity, TabActivity::None);
    }

    #[test]
    fn same_session_moves_are_unchanged() {
        let (mut st, ids) = state_with_sessions(&[
            ("main", &[(2, custom()), (1, bsp())]),
            ("other", &[(1, bsp())]),
        ]);
        let (a, b, c) = (ids[0][0][0], ids[0][0][1], ids[0][1][0]);
        let target = tab_id_in(&st, "main", 1);
        let other_before = snapshot_of(&st, "other");

        assert_eq!(
            st.move_pane_to_tab(
                "main",
                b,
                to(MoveTarget::Tab(target), "main"),
                LayoutMode::default()
            ),
            Ok(at("main", 1))
        );
        let main = sess_named(&st, "main");
        assert_eq!(main.active_tab, 1);
        assert_eq!(main.tabs[0].pane_order, vec![a]);
        assert_eq!(main.tabs[1].pane_order, vec![c, b]);

        assert_eq!(
            st.move_pane_to_tab(
                "main",
                a,
                to(MoveTarget::NewTab, "main"),
                LayoutMode::default()
            ),
            Ok(at("main", 1))
        );
        let main = sess_named(&st, "main");
        assert_eq!(main.tabs.len(), 2, "the emptied source tab is removed");
        assert_eq!(main.tabs[1].pane_order, vec![a]);
        assert_eq!(main.tabs[1].name, "Tab 3");
        assert_eq!(snapshot_of(&st, "other"), other_before);
    }

    #[test]
    fn session_of_pane_finds_a_pane_in_any_session() {
        let (st, ids) = state_with_sessions(&[
            ("main", &[(2, custom()), (1, bsp())]),
            ("other", &[(1, bsp()), (2, bsp())]),
        ]);
        for (session, tabs) in [("main", &ids[0]), ("other", &ids[1])] {
            for pane in tabs.iter().flatten() {
                assert_eq!(st.session_of_pane(*pane), Some(session), "pane {pane}");
            }
        }
    }

    #[test]
    fn session_of_pane_follows_a_moved_pane() {
        let (mut st, ids) =
            state_with_sessions(&[("main", &[(2, custom())]), ("other", &[(1, bsp())])]);
        let b = ids[0][0][1];
        st.move_pane_to_tab(
            "main",
            b,
            to(MoveTarget::NewTab, "other"),
            LayoutMode::default(),
        )
        .expect("move");
        assert_eq!(st.session_of_pane(b), Some("other"));
    }

    #[test]
    fn session_of_pane_includes_the_popup_pane() {
        let (mut st, _ids) =
            state_with_sessions(&[("main", &[(1, custom())]), ("other", &[(1, bsp())])]);
        let popup = st.next_pane_id();
        st.sessions.get_mut("other").expect("other").tabs[0].popup_pane = Some(popup);
        assert_eq!(st.session_of_pane(popup), Some("other"));
    }

    #[test]
    fn session_of_pane_is_none_for_an_id_never_issued_or_reaped() {
        let (mut st, ids) =
            state_with_sessions(&[("main", &[(1, custom())]), ("other", &[(1, bsp())])]);
        let never = st.next_pane_id();
        assert_eq!(st.session_of_pane(never), None);
        let reaped = st.delete_session("other").expect("delete");
        assert_eq!(reaped, vec![ids[1][0][0]]);
        assert_eq!(st.session_of_pane(ids[1][0][0]), None);
    }
}
