//! Layout engine for Remux terminal multiplexer.
//!
//! This module implements a tree-based layout system where panes can be
//! arranged in splits (horizontal/vertical) and stacks (tabbed panes).
//! The layout engine is pure -- no I/O, no async -- just data structure
//! manipulation and geometric computation.

use serde::{Deserialize, Serialize};

/// Unique identifier for a pane.
pub type PaneId = u64;

/// Trait for layout algorithms that arrange panes automatically.
pub trait LayoutAlgorithm: Send + Sync {
    /// Human-readable name for this layout mode.
    fn name(&self) -> &str;
    /// Build a layout tree from the given pane list.
    /// `active_pane` is the currently focused pane.
    fn build_tree(&self, panes: &[PaneId], active_pane: PaneId) -> LayoutNode;
}

// ---------------------------------------------------------------------------
// Layout algorithm implementations
// ---------------------------------------------------------------------------

/// BSP (Binary Space Partitioning) layout.
///
/// Each pane splits the previous pane's area, alternating between vertical
/// and horizontal directions.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BspLayout;

impl LayoutAlgorithm for BspLayout {
    fn name(&self) -> &str {
        "bsp"
    }

    fn build_tree(&self, panes: &[PaneId], active_pane: PaneId) -> LayoutNode {
        if panes.is_empty() {
            return LayoutNode::new_stack(active_pane);
        }
        if panes.len() == 1 {
            return LayoutNode::new_stack(panes[0]);
        }
        // Build from the last pane backwards, wrapping each step in a split.
        let mut node = LayoutNode::new_stack(panes[panes.len() - 1]);
        for i in (0..panes.len() - 1).rev() {
            let direction = if i % 2 == 0 {
                Direction::Vertical
            } else {
                Direction::Horizontal
            };
            node = LayoutNode::Split {
                direction,
                ratio: 0.5,
                first: Box::new(LayoutNode::new_stack(panes[i])),
                second: Box::new(node),
            };
        }
        node
    }
}

/// Where the master pane sits. `Center` splits the other panes between a left
/// and a right column (with two panes the master is on the left). `Left` and
/// `Right` put the master at full height on that side and the others in one
/// column beside it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum MasterPosition {
    #[default]
    Center,
    Left,
    Right,
}

/// Master layout: one master pane, with the other panes in columns beside it.
///
/// `master`, `master_left` and `master_right` are one type with a `position`,
/// not three [`LayoutMode`] variants, because an unknown variant fails the
/// whole `state.json` and an older build would then start with no sessions. An
/// older build ignores the unknown field and shows the centred layout.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct MasterLayout {
    /// The pane that occupies the master slot. `None` means "use the first
    /// pane". Tracked by id (not index) so closing or adding panes can never
    /// silently hand the master slot to a different pane.
    pub master_pane: Option<PaneId>,
    pub master_ratio: f32,
    pub position: MasterPosition,
}

impl MasterLayout {
    /// The default master layout at `position`, with no pane chosen as master.
    pub fn at(position: MasterPosition) -> Self {
        Self {
            position,
            ..Self::default()
        }
    }
}

impl Default for MasterLayout {
    fn default() -> Self {
        Self {
            master_pane: None,
            master_ratio: 0.6,
            position: MasterPosition::Center,
        }
    }
}

impl LayoutAlgorithm for MasterLayout {
    fn name(&self) -> &str {
        match self.position {
            MasterPosition::Center => "master",
            MasterPosition::Left => "master_left",
            MasterPosition::Right => "master_right",
        }
    }

    fn build_tree(&self, panes: &[PaneId], _active_pane: PaneId) -> LayoutNode {
        if panes.is_empty() {
            return LayoutNode::new_stack(_active_pane);
        }
        if panes.len() == 1 {
            return LayoutNode::new_stack(panes[0]);
        }

        let master_ratio = self.master_ratio;
        // Fall back to the first pane when the master is unset or has been
        // closed, so the master slot is always deterministic.
        let master_pane = self
            .master_pane
            .filter(|id| panes.contains(id))
            .unwrap_or(panes[0]);
        let others: Vec<PaneId> = panes
            .iter()
            .copied()
            .filter(|&p| p != master_pane)
            .collect();

        let side_column = || {
            fold_equal(
                others.iter().map(|&p| LayoutNode::new_stack(p)).collect(),
                Direction::Horizontal,
            )
        };
        match self.position {
            MasterPosition::Center => {}
            MasterPosition::Left => {
                return LayoutNode::Split {
                    direction: Direction::Vertical,
                    ratio: master_ratio,
                    first: Box::new(LayoutNode::new_stack(master_pane)),
                    second: Box::new(side_column()),
                };
            }
            MasterPosition::Right => {
                return LayoutNode::Split {
                    direction: Direction::Vertical,
                    ratio: 1.0 - master_ratio,
                    first: Box::new(side_column()),
                    second: Box::new(LayoutNode::new_stack(master_pane)),
                };
            }
        }

        if others.len() == 1 {
            // 2 panes: simple vertical split, master on left.
            return LayoutNode::Split {
                direction: Direction::Vertical,
                ratio: master_ratio,
                first: Box::new(LayoutNode::new_stack(master_pane)),
                second: Box::new(LayoutNode::new_stack(others[0])),
            };
        }

        // Helper closure to build a vertical column of panes with equal-height
        // horizontal splits.
        let build_col = |col_panes: &[PaneId]| -> LayoutNode {
            assert!(!col_panes.is_empty());
            if col_panes.len() == 1 {
                return LayoutNode::new_stack(col_panes[0]);
            }
            let mut node = LayoutNode::new_stack(col_panes[col_panes.len() - 1]);
            for i in (0..col_panes.len() - 1).rev() {
                let remaining = col_panes.len() - i;
                node = LayoutNode::Split {
                    direction: Direction::Horizontal,
                    ratio: 1.0 / remaining as f32,
                    first: Box::new(LayoutNode::new_stack(col_panes[i])),
                    second: Box::new(node),
                };
            }
            node
        };

        // 3+ panes: three-column layout.
        let mut left = Vec::new();
        let mut right = Vec::new();
        for (i, &p) in others.iter().enumerate() {
            if i % 2 == 0 {
                left.push(p);
            } else {
                right.push(p);
            }
        }

        let master_node = LayoutNode::new_stack(master_pane);
        let side_share = (1.0 - master_ratio) / 2.0;

        match (left.is_empty(), right.is_empty()) {
            (true, true) => master_node,
            (true, false) => LayoutNode::Split {
                direction: Direction::Vertical,
                ratio: master_ratio,
                first: Box::new(master_node),
                second: Box::new(build_col(&right)),
            },
            (false, true) => LayoutNode::Split {
                direction: Direction::Vertical,
                ratio: side_share,
                first: Box::new(build_col(&left)),
                second: Box::new(master_node),
            },
            (false, false) => {
                let outer_ratio = side_share;
                let inner_ratio = master_ratio / (master_ratio + side_share);
                LayoutNode::Split {
                    direction: Direction::Vertical,
                    ratio: outer_ratio,
                    first: Box::new(build_col(&left)),
                    second: Box::new(LayoutNode::Split {
                        direction: Direction::Vertical,
                        ratio: inner_ratio,
                        first: Box::new(master_node),
                        second: Box::new(build_col(&right)),
                    }),
                }
            }
        }
    }
}

/// Monocle layout: all panes in a single full-screen stack.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MonocleLayout;

impl LayoutAlgorithm for MonocleLayout {
    fn name(&self) -> &str {
        "monocle"
    }

    fn build_tree(&self, panes: &[PaneId], active_pane: PaneId) -> LayoutNode {
        if panes.is_empty() {
            return LayoutNode::new_stack(active_pane);
        }
        let active = panes.iter().position(|&p| p == active_pane).unwrap_or(0);
        LayoutNode::Stack {
            panes: panes.to_vec(),
            names: vec![String::new(); panes.len()],
            custom_names: vec![None; panes.len()],
            active,
        }
    }
}

/// Grid layout: all panes arranged in a balanced grid of equal-size cells.
///
/// Panes are laid out row-major into a `cols x rows` grid where
/// `cols = ceil(sqrt(n))`. The last row may hold fewer panes, in which case
/// its cells are wider (each row is split only among the panes assigned to it).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GridLayout;

impl LayoutAlgorithm for GridLayout {
    fn name(&self) -> &str {
        "grid"
    }

    fn build_tree(&self, panes: &[PaneId], active_pane: PaneId) -> LayoutNode {
        if panes.is_empty() {
            return LayoutNode::new_stack(active_pane);
        }
        if panes.len() == 1 {
            return LayoutNode::new_stack(panes[0]);
        }

        // cols = ceil(sqrt(n)); rows follow from row-major chunking below.
        let cols = (panes.len() as f64).sqrt().ceil() as usize;

        // Each row is an inner Vertical split of its panes (columns, left to
        // right); the rows are stacked by an outer Horizontal split (top to
        // bottom). A short final row splits among fewer panes, so its cells
        // are wider -- that falls out of chunking naturally.
        let rows: Vec<LayoutNode> = panes
            .chunks(cols)
            .map(|row| {
                let cells: Vec<LayoutNode> =
                    row.iter().map(|&p| LayoutNode::new_stack(p)).collect();
                fold_equal(cells, Direction::Vertical)
            })
            .collect();
        fold_equal(rows, Direction::Horizontal)
    }
}

/// Fold a non-empty list of nodes into equal-size splits along `direction`,
/// using the same right-folded `1.0 / remaining` ratios as MasterLayout's
/// `build_col` so ratios match the codebase convention.
fn fold_equal(mut nodes: Vec<LayoutNode>, direction: Direction) -> LayoutNode {
    let mut node = nodes
        .pop()
        .expect("fold_equal requires a non-empty node list");
    let mut remaining = 1usize;
    while let Some(first) = nodes.pop() {
        remaining += 1;
        node = LayoutNode::Split {
            direction: direction.clone(),
            ratio: 1.0 / remaining as f32,
            first: Box::new(first),
            second: Box::new(node),
        };
    }
    node
}

/// Lay every pane out along one axis in equal slices, in `panes` order.
fn build_line(panes: &[PaneId], active_pane: PaneId, direction: Direction) -> LayoutNode {
    if panes.is_empty() {
        return LayoutNode::new_stack(active_pane);
    }
    let cells: Vec<LayoutNode> = panes.iter().map(|&p| LayoutNode::new_stack(p)).collect();
    fold_equal(cells, direction)
}

/// Columns layout: all panes side by side, left to right, in equal widths.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ColumnsLayout;

impl LayoutAlgorithm for ColumnsLayout {
    fn name(&self) -> &str {
        "columns"
    }

    fn build_tree(&self, panes: &[PaneId], active_pane: PaneId) -> LayoutNode {
        build_line(panes, active_pane, Direction::Vertical)
    }
}

/// Rows layout: all panes stacked top to bottom, in equal heights.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RowsLayout;

impl LayoutAlgorithm for RowsLayout {
    fn name(&self) -> &str {
        "rows"
    }

    fn build_tree(&self, panes: &[PaneId], active_pane: PaneId) -> LayoutNode {
        build_line(panes, active_pane, Direction::Horizontal)
    }
}

/// Custom layout: the user has manually arranged splits; no automatic rebuild.
///
/// The `build_tree` method is a fallback that delegates to BSP. In normal
/// usage, the daemon uses the existing `tab.layout` directly for Custom mode.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CustomLayout;

impl LayoutAlgorithm for CustomLayout {
    fn name(&self) -> &str {
        "custom"
    }

    fn build_tree(&self, panes: &[PaneId], active_pane: PaneId) -> LayoutNode {
        // Custom mode doesn't rebuild -- this is a fallback that shouldn't
        // normally be called. Delegate to BSP for a reasonable default.
        BspLayout.build_tree(panes, active_pane)
    }
}

// ---------------------------------------------------------------------------
// LayoutMode enum
// ---------------------------------------------------------------------------

/// Automatic layout mode for a tab.
///
/// When set to anything other than `Custom`, the layout tree is rebuilt
/// automatically from `pane_order` whenever panes are added or removed.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum LayoutMode {
    /// Binary Space Partitioning: alternates V/H splits, always splitting
    /// the last-added pane's slot.
    Bsp(BspLayout),
    /// Master layout: one master pane, in the center or on one side, with the
    /// other panes in columns beside it.
    Master(MasterLayout),
    /// Monocle: all panes in a single full-screen stack.
    Monocle(MonocleLayout),
    /// Grid: all panes in a balanced grid of equal-size cells.
    Grid(GridLayout),
    /// Columns: all panes side by side in equal widths.
    Columns(ColumnsLayout),
    /// Rows: all panes stacked top to bottom in equal heights.
    Rows(RowsLayout),
    /// Custom: the user has manually arranged splits; no automatic rebuild.
    Custom(CustomLayout),
}

impl LayoutMode {
    /// Build a layout tree from the given pane list using the current mode's
    /// algorithm.
    pub fn build_tree(&self, panes: &[PaneId], active_pane: PaneId) -> LayoutNode {
        match self {
            LayoutMode::Bsp(l) => l.build_tree(panes, active_pane),
            LayoutMode::Master(l) => l.build_tree(panes, active_pane),
            LayoutMode::Monocle(l) => l.build_tree(panes, active_pane),
            LayoutMode::Grid(l) => l.build_tree(panes, active_pane),
            LayoutMode::Columns(l) => l.build_tree(panes, active_pane),
            LayoutMode::Rows(l) => l.build_tree(panes, active_pane),
            LayoutMode::Custom(l) => l.build_tree(panes, active_pane),
        }
    }

    /// Human-readable name for this layout mode.
    pub fn name(&self) -> &str {
        match self {
            LayoutMode::Bsp(l) => l.name(),
            LayoutMode::Master(l) => l.name(),
            LayoutMode::Monocle(l) => l.name(),
            LayoutMode::Grid(l) => l.name(),
            LayoutMode::Columns(l) => l.name(),
            LayoutMode::Rows(l) => l.name(),
            LayoutMode::Custom(l) => l.name(),
        }
    }

    /// Cycle to the next automatic layout mode.
    /// Order: Bsp -> Master -> master_left -> master_right -> Monocle -> Grid
    /// -> Columns -> Rows -> Bsp (Custom also goes to Bsp).
    pub fn next(&self) -> LayoutMode {
        match self {
            LayoutMode::Bsp(_) => LayoutMode::Master(MasterLayout::default()),
            LayoutMode::Master(m) => match m.position {
                MasterPosition::Center => {
                    LayoutMode::Master(MasterLayout::at(MasterPosition::Left))
                }
                MasterPosition::Left => LayoutMode::Master(MasterLayout::at(MasterPosition::Right)),
                MasterPosition::Right => LayoutMode::Monocle(MonocleLayout),
            },
            LayoutMode::Monocle(_) => LayoutMode::Grid(GridLayout),
            LayoutMode::Grid(_) => LayoutMode::Columns(ColumnsLayout),
            LayoutMode::Columns(_) => LayoutMode::Rows(RowsLayout),
            LayoutMode::Rows(_) => LayoutMode::Bsp(BspLayout),
            LayoutMode::Custom(_) => LayoutMode::Bsp(BspLayout),
        }
    }

    /// `self` with `old`'s master pane and ratio when both are master layouts,
    /// so a switch that only moves the master's side does not also put a
    /// different pane in the master slot.
    pub fn keeping_master_of(mut self, old: &LayoutMode) -> LayoutMode {
        if let (LayoutMode::Master(new), LayoutMode::Master(old)) = (&mut self, old) {
            new.master_pane = old.master_pane;
            new.master_ratio = old.master_ratio;
        }
        self
    }

    /// Cycle to the next automatic layout mode that `enabled` allows, in the
    /// order of [`LayoutMode::next`].
    ///
    /// The search stops after one full cycle. `allows` treats all-off as
    /// all-on, so a full cycle always finds a mode while `allows` and
    /// `none_enabled` read the same fields. If they disagree, this returns
    /// the unfiltered next mode instead of looping, because the daemon calls
    /// it with the server state lock held.
    pub fn next_enabled(&self, enabled: &EnabledLayouts) -> LayoutMode {
        let mut mode = self.next();
        for _ in 0..LayoutMode::automatic_modes().len() {
            if enabled.allows(&mode) {
                return mode;
            }
            mode = mode.next();
        }
        self.next()
    }

    /// Whether [`LayoutMode::next_enabled`] wraps back to the start of the
    /// cycle from here: `self` is the last enabled mode, or past it.
    pub fn is_last_enabled(&self, enabled: &EnabledLayouts) -> bool {
        match (self.cycle_index(), self.next_enabled(enabled).cycle_index()) {
            (Some(current), Some(next)) => next <= current,
            _ => false,
        }
    }

    /// Every automatic layout mode, in the order of [`LayoutMode::next`].
    pub fn automatic_modes() -> [LayoutMode; 8] {
        [
            LayoutMode::Bsp(BspLayout),
            LayoutMode::Master(MasterLayout::default()),
            LayoutMode::Master(MasterLayout::at(MasterPosition::Left)),
            LayoutMode::Master(MasterLayout::at(MasterPosition::Right)),
            LayoutMode::Monocle(MonocleLayout),
            LayoutMode::Grid(GridLayout),
            LayoutMode::Columns(ColumnsLayout),
            LayoutMode::Rows(RowsLayout),
        ]
    }

    /// The mode whose [`LayoutMode::name`] is `name`, in its default state.
    pub fn from_name(name: &str) -> Option<LayoutMode> {
        if name == CustomLayout.name() {
            return Some(LayoutMode::Custom(CustomLayout));
        }
        Self::automatic_modes()
            .into_iter()
            .find(|mode| mode.name() == name)
    }

    fn cycle_index(&self) -> Option<usize> {
        match self {
            LayoutMode::Bsp(_) => Some(0),
            LayoutMode::Master(m) => Some(match m.position {
                MasterPosition::Center => 1,
                MasterPosition::Left => 2,
                MasterPosition::Right => 3,
            }),
            LayoutMode::Monocle(_) => Some(4),
            LayoutMode::Grid(_) => Some(5),
            LayoutMode::Columns(_) => Some(6),
            LayoutMode::Rows(_) => Some(7),
            LayoutMode::Custom(_) => None,
        }
    }

    /// Returns `true` if this mode automatically rebuilds the layout tree.
    pub fn is_automatic(&self) -> bool {
        !matches!(self, LayoutMode::Custom(_))
    }
}

/// Which automatic layouts the cycle visits, from the `[layouts]` config
/// section. Custom is manual, so it is not listed and always allowed.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct EnabledLayouts {
    pub bsp: bool,
    pub master: bool,
    pub master_left: bool,
    pub master_right: bool,
    pub monocle: bool,
    pub grid: bool,
    pub columns: bool,
    pub rows: bool,
}

impl Default for EnabledLayouts {
    fn default() -> Self {
        Self {
            bsp: true,
            master: true,
            master_left: true,
            master_right: true,
            monocle: true,
            grid: true,
            columns: true,
            rows: true,
        }
    }
}

impl EnabledLayouts {
    /// True when every automatic layout is switched off, which is treated as
    /// all of them on so the cycle is never empty.
    pub fn none_enabled(&self) -> bool {
        !(self.bsp
            || self.master
            || self.master_left
            || self.master_right
            || self.monocle
            || self.grid
            || self.columns
            || self.rows)
    }

    pub fn allows(&self, mode: &LayoutMode) -> bool {
        if self.none_enabled() {
            return true;
        }
        match mode {
            LayoutMode::Bsp(_) => self.bsp,
            LayoutMode::Master(m) => match m.position {
                MasterPosition::Center => self.master,
                MasterPosition::Left => self.master_left,
                MasterPosition::Right => self.master_right,
            },
            LayoutMode::Monocle(_) => self.monocle,
            LayoutMode::Grid(_) => self.grid,
            LayoutMode::Columns(_) => self.columns,
            LayoutMode::Rows(_) => self.rows,
            LayoutMode::Custom(_) => true,
        }
    }

    /// The names of the automatic layouts this allows, in cycle order.
    pub fn automatic_names(&self) -> Vec<String> {
        LayoutMode::automatic_modes()
            .iter()
            .filter(|mode| self.allows(mode))
            .map(|mode| mode.name().to_string())
            .collect()
    }

    /// `mode` if it is allowed, else the first enabled mode in cycle order.
    pub fn or_first(&self, mode: LayoutMode) -> LayoutMode {
        if self.allows(&mode) {
            mode
        } else {
            LayoutMode::Custom(CustomLayout).next_enabled(self)
        }
    }
}

impl Default for LayoutMode {
    fn default() -> Self {
        LayoutMode::Bsp(BspLayout)
    }
}

/// Direction of a split: Horizontal divides top/bottom, Vertical divides left/right.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Direction {
    Horizontal,
    Vertical,
}

/// Direction for focus navigation (4-directional).
///
/// Derives `Serialize`/`Deserialize` so it can travel on the wire as the shared
/// direction argument for the view resize/move intents in [`crate::protocol`]
/// (reusing this enum rather than defining a parallel one).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum FocusDirection {
    Left,
    Right,
    Up,
    Down,
}

/// A node in the layout tree.
///
/// The tree is a binary tree where internal nodes are `Split` and leaf nodes
/// are `Stack`. Each `Stack` holds one or more panes, with one being active
/// (visible).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum LayoutNode {
    /// A split divides space between two child nodes.
    Split {
        direction: Direction,
        /// Ratio allocated to `first` child (0.0..=1.0).
        ratio: f32,
        first: Box<LayoutNode>,
        second: Box<LayoutNode>,
    },
    /// A stack holds one or more panes in a tabbed arrangement.
    Stack {
        panes: Vec<PaneId>,
        /// Display names for each pane, parallel to `panes`.
        #[serde(default)]
        names: Vec<String>,
        /// Custom names set by the user, parallel to `panes`.
        /// `Some(name)` means the user set a custom name; `None` means
        /// auto-detect from the running process.
        #[serde(default)]
        custom_names: Vec<Option<String>>,
        /// Index into `panes` for the currently visible pane.
        active: usize,
    },
}

/// An axis-aligned rectangle for pane geometry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
}

// ---------------------------------------------------------------------------
// Popup terminal geometry
// ---------------------------------------------------------------------------

/// Lower bound for a popup's width/height percentage.
pub const POPUP_MIN_PCT: u8 = 20;

/// Upper bound for a popup's width/height percentage.
pub const POPUP_MAX_PCT: u8 = 100;

/// Minimum interior (content) width of a popup, in cells.
pub const POPUP_MIN_INTERIOR_COLS: u16 = 10;

/// Minimum interior (content) height of a popup, in cells.
pub const POPUP_MIN_INTERIOR_ROWS: u16 = 3;

/// Clamp a `(width_pct, height_pct)` popup size into the supported range.
///
/// Applied both when a percentage arrives from config and on every runtime
/// resize, so a session's stored size can never drift outside the bounds.
pub fn clamp_popup_size(size: (u8, u8)) -> (u8, u8) {
    (
        size.0.clamp(POPUP_MIN_PCT, POPUP_MAX_PCT),
        size.1.clamp(POPUP_MIN_PCT, POPUP_MAX_PCT),
    )
}

/// The rectangle a session's popup terminal occupies, centered inside `area`.
///
/// `size` is `(width_pct, height_pct)`; it is clamped by [`clamp_popup_size`]
/// first. The result is then clamped so the popup always has a usable interior
/// (`POPUP_MIN_INTERIOR_COLS` x `POPUP_MIN_INTERIOR_ROWS` plus a 1-cell frame on
/// each side) and can never overflow `area` -- on a terminal too small for even
/// the minimum, the popup simply fills `area`.
///
/// Centering biases up/left on an odd remainder (integer division), matching how
/// the rest of the compositor rounds.
pub fn popup_rect(area: Rect, size: (u8, u8)) -> Rect {
    let (width_pct, height_pct) = clamp_popup_size(size);

    // Border-inclusive minimums: the interior plus a 1-cell frame per side.
    let min_width = POPUP_MIN_INTERIOR_COLS + 2;
    let min_height = POPUP_MIN_INTERIOR_ROWS + 2;

    // u32 intermediates: 65535 * 100 overflows u16.
    let width = ((area.width as u32 * width_pct as u32) / 100) as u16;
    let width = width.max(min_width).min(area.width);
    let height = ((area.height as u32 * height_pct as u32) / 100) as u16;
    let height = height.max(min_height).min(area.height);

    Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + (area.height - height) / 2,
        width,
        height,
    }
}

/// Minimum pane dimension in either axis.
const MIN_PANE_SIZE: u16 = 2;

/// Minimum ratio for a split (prevents invisible panes).
const MIN_RATIO: f32 = 0.1;

/// Maximum ratio for a split.
const MAX_RATIO: f32 = 0.9;

impl LayoutNode {
    /// Create a new stack containing a single pane.
    pub fn new_stack(pane_id: PaneId) -> Self {
        LayoutNode::Stack {
            panes: vec![pane_id],
            names: vec![String::new()],
            custom_names: vec![None],
            active: 0,
        }
    }

    /// Split the stack containing `target_pane` vertically (left/right).
    ///
    /// The original stack becomes the left child, and a new stack with
    /// `new_pane` becomes the right child.
    ///
    /// Returns `true` if the split was performed.
    pub fn split_vertical(&mut self, target_pane: PaneId, new_pane: PaneId) -> bool {
        log::debug!(
            "layout: split_vertical target={}, new={}",
            target_pane,
            new_pane
        );
        self.split_at(target_pane, new_pane, Direction::Vertical)
    }

    /// Split the stack containing `target_pane` horizontally (top/bottom).
    ///
    /// The original stack becomes the top child, and a new stack with
    /// `new_pane` becomes the bottom child.
    ///
    /// Returns `true` if the split was performed.
    pub fn split_horizontal(&mut self, target_pane: PaneId, new_pane: PaneId) -> bool {
        log::debug!(
            "layout: split_horizontal target={}, new={}",
            target_pane,
            new_pane
        );
        self.split_at(target_pane, new_pane, Direction::Horizontal)
    }

    /// Generic split helper. Finds the leaf containing `target_pane` and
    /// replaces it with a Split node.
    fn split_at(&mut self, target_pane: PaneId, new_pane: PaneId, direction: Direction) -> bool {
        self.split_leaf_with(
            target_pane,
            LayoutNode::new_stack(new_pane),
            direction,
            false,
        )
    }

    /// Replace the leaf containing `target_pane` with a Split of that leaf and
    /// `leaf`. `leaf` becomes the first child when `leaf_first` is set, the
    /// second otherwise.
    fn split_leaf_with(
        &mut self,
        target_pane: PaneId,
        leaf: LayoutNode,
        direction: Direction,
        leaf_first: bool,
    ) -> bool {
        match self {
            LayoutNode::Stack { panes, .. } => {
                if !panes.contains(&target_pane) {
                    return false;
                }
                let original = std::mem::replace(self, LayoutNode::new_stack(0));
                let (first, second) = if leaf_first {
                    (leaf, original)
                } else {
                    (original, leaf)
                };
                *self = LayoutNode::Split {
                    direction,
                    ratio: 0.5,
                    first: Box::new(first),
                    second: Box::new(second),
                };
                true
            }
            LayoutNode::Split { first, second, .. } => {
                if contains_pane(first, target_pane) {
                    first.split_leaf_with(target_pane, leaf, direction, leaf_first)
                } else {
                    second.split_leaf_with(target_pane, leaf, direction, leaf_first)
                }
            }
        }
    }

    /// Adjust the ratio of the nearest ancestor Split of the pane in the
    /// given direction.
    ///
    /// `delta` is the change to apply (positive increases the first child's
    /// share). The ratio is clamped to \[0.1, 0.9\].
    ///
    /// Returns `true` if a matching split was found and adjusted.
    pub fn resize(&mut self, pane_id: PaneId, direction: Direction, delta: f32) -> bool {
        match self {
            LayoutNode::Stack { .. } => false,
            LayoutNode::Split {
                direction: split_dir,
                ratio,
                first,
                second,
            } => {
                let in_first = contains_pane(first, pane_id);
                let in_second = contains_pane(second, pane_id);

                if !in_first && !in_second {
                    return false;
                }

                // If this split matches the requested direction, try to
                // recurse into a deeper matching split first.
                if *split_dir == direction {
                    if in_first && first.resize(pane_id, direction.clone(), delta) {
                        return true;
                    }
                    if in_second && second.resize(pane_id, direction.clone(), delta) {
                        return true;
                    }

                    // No deeper match -- adjust this split's ratio.
                    let new_ratio = if in_first {
                        *ratio + delta
                    } else {
                        *ratio - delta
                    };
                    *ratio = new_ratio.clamp(MIN_RATIO, MAX_RATIO);
                    return true;
                }

                // Direction doesn't match -- recurse into the branch that
                // contains the pane.
                if in_first {
                    return first.resize(pane_id, direction, delta);
                }
                second.resize(pane_id, direction, delta)
            }
        }
    }

    /// Remove a pane from the layout.
    ///
    /// - If the pane's stack still has other panes, the next pane becomes active.
    /// - If the stack becomes empty, the parent Split is collapsed (replaced
    ///   by the sibling node).
    ///
    /// Returns the pane that should receive focus, or `None` if the layout
    /// is now empty.
    pub fn close_pane(&mut self, pane_id: PaneId) -> Option<PaneId> {
        log::debug!("layout: close_pane pane_id={}", pane_id);
        match self {
            LayoutNode::Stack {
                panes,
                names,
                custom_names,
                active,
            } => {
                let pos = panes.iter().position(|&p| p == pane_id)?;
                panes.remove(pos);
                if pos < names.len() {
                    names.remove(pos);
                }
                if pos < custom_names.len() {
                    custom_names.remove(pos);
                }
                if panes.is_empty() {
                    return None;
                }
                if *active >= panes.len() {
                    *active = panes.len() - 1;
                } else if *active > pos {
                    *active -= 1;
                }
                Some(panes[*active])
            }
            LayoutNode::Split { first, second, .. } => {
                let in_first = contains_pane(first, pane_id);
                let in_second = contains_pane(second, pane_id);

                if in_first {
                    let result = first.close_pane(pane_id);
                    if result.is_some() {
                        return result;
                    }
                    // First child is now empty -- collapse to second.
                    let sibling = *second.clone();
                    *self = sibling;
                    return self.active_pane();
                }

                if in_second {
                    let result = second.close_pane(pane_id);
                    if result.is_some() {
                        return result;
                    }
                    // Second child is now empty -- collapse to first.
                    let sibling = *first.clone();
                    *self = sibling;
                    return self.active_pane();
                }

                None
            }
        }
    }

    /// Add a pane to the stack containing `target_pane` and make it active.
    ///
    /// Returns `true` if the target stack was found and the pane was added.
    pub fn add_to_stack(&mut self, target_pane: PaneId, new_pane: PaneId) -> bool {
        self.push_into_stack(target_pane, new_pane, String::new(), None)
    }

    fn push_into_stack(
        &mut self,
        target_pane: PaneId,
        new_pane: PaneId,
        name: String,
        custom_name: Option<String>,
    ) -> bool {
        match self {
            LayoutNode::Stack {
                panes,
                names,
                custom_names,
                active,
            } => {
                if panes.contains(&target_pane) {
                    // `names`/`custom_names` may be shorter than `panes` in a
                    // state file written before they existed. Pad them first so
                    // the pushed name lands at the same index as the pane.
                    names.resize(panes.len(), String::new());
                    custom_names.resize(panes.len(), None);
                    panes.push(new_pane);
                    names.push(name);
                    custom_names.push(custom_name);
                    *active = panes.len() - 1;
                    true
                } else {
                    false
                }
            }
            LayoutNode::Split { first, second, .. } => {
                if contains_pane(first, target_pane) {
                    return first.push_into_stack(target_pane, new_pane, name, custom_name);
                }
                second.push_into_stack(target_pane, new_pane, name, custom_name)
            }
        }
    }

    /// Cycle to the next pane in the stack containing `current_pane` (wraps).
    ///
    /// Returns the new active pane ID, or `None` if the pane was not found.
    pub fn stack_next(&mut self, current_pane: PaneId) -> Option<PaneId> {
        match self {
            LayoutNode::Stack { panes, active, .. } => {
                let pos = panes.iter().position(|&p| p == current_pane)?;
                if panes.len() <= 1 {
                    return Some(current_pane);
                }
                *active = (pos + 1) % panes.len();
                Some(panes[*active])
            }
            LayoutNode::Split { first, second, .. } => first
                .stack_next(current_pane)
                .or_else(|| second.stack_next(current_pane)),
        }
    }

    /// Cycle to the previous pane in the stack containing `current_pane` (wraps).
    ///
    /// Returns the new active pane ID, or `None` if the pane was not found.
    pub fn stack_prev(&mut self, current_pane: PaneId) -> Option<PaneId> {
        match self {
            LayoutNode::Stack { panes, active, .. } => {
                let pos = panes.iter().position(|&p| p == current_pane)?;
                if panes.len() <= 1 {
                    return Some(current_pane);
                }
                *active = if pos == 0 { panes.len() - 1 } else { pos - 1 };
                Some(panes[*active])
            }
            LayoutNode::Split { first, second, .. } => first
                .stack_prev(current_pane)
                .or_else(|| second.stack_prev(current_pane)),
        }
    }

    /// Make `pane_id` the visible pane of the stack that holds it. The tree is
    /// left as it was when no stack holds `pane_id`.
    pub fn activate(&mut self, pane_id: PaneId) {
        match self {
            LayoutNode::Stack { panes, active, .. } => {
                if let Some(pos) = panes.iter().position(|&p| p == pane_id) {
                    *active = pos;
                }
            }
            LayoutNode::Split { first, second, .. } => {
                if contains_pane(first, pane_id) {
                    first.activate(pane_id);
                } else {
                    second.activate(pane_id);
                }
            }
        }
    }

    /// Get the active pane ID of the first (leftmost/topmost) stack.
    pub fn active_pane(&self) -> Option<PaneId> {
        match self {
            LayoutNode::Stack { panes, active, .. } => {
                if panes.is_empty() {
                    None
                } else {
                    Some(panes[*active])
                }
            }
            LayoutNode::Split { first, .. } => first.active_pane(),
        }
    }
}

// ---------------------------------------------------------------------------
// Pane naming helpers
// ---------------------------------------------------------------------------

/// Set the display name for a pane in the layout tree.
///
/// Returns `true` if the pane was found and its name was set.
pub fn set_pane_name(node: &mut LayoutNode, pane_id: PaneId, name: &str) -> bool {
    match node {
        LayoutNode::Stack { panes, names, .. } => {
            if let Some(pos) = panes.iter().position(|&p| p == pane_id) {
                // Ensure names vec is long enough.
                while names.len() <= pos {
                    names.push(String::new());
                }
                names[pos] = name.to_string();
                true
            } else {
                false
            }
        }
        LayoutNode::Split { first, second, .. } => {
            if set_pane_name(first, pane_id, name) {
                return true;
            }
            set_pane_name(second, pane_id, name)
        }
    }
}

/// Set a custom (user-assigned) name for a pane. When a custom name is set,
/// the daemon will use it instead of auto-detecting from the process.
///
/// Returns `true` if the pane was found and its custom name was set.
pub fn set_pane_custom_name(node: &mut LayoutNode, pane_id: PaneId, name: &str) -> bool {
    match node {
        LayoutNode::Stack {
            panes,
            custom_names,
            ..
        } => {
            if let Some(pos) = panes.iter().position(|&p| p == pane_id) {
                // Ensure custom_names vec is long enough.
                while custom_names.len() <= pos {
                    custom_names.push(None);
                }
                custom_names[pos] = Some(name.to_string());
                true
            } else {
                false
            }
        }
        LayoutNode::Split { first, second, .. } => {
            if set_pane_custom_name(first, pane_id, name) {
                return true;
            }
            set_pane_custom_name(second, pane_id, name)
        }
    }
}

/// Get the custom name for a pane, if any.
///
/// Returns `Some(Some(name))` if the pane has a user-set custom name,
/// `Some(None)` if the pane exists but has no custom name (auto-detect),
/// or `None` if the pane was not found.
pub fn get_pane_custom_name(node: &LayoutNode, pane_id: PaneId) -> Option<Option<String>> {
    match node {
        LayoutNode::Stack {
            panes,
            custom_names,
            ..
        } => panes
            .iter()
            .position(|&p| p == pane_id)
            .map(|pos| custom_names.get(pos).cloned().unwrap_or(None)),
        LayoutNode::Split { first, second, .. } => {
            get_pane_custom_name(first, pane_id).or_else(|| get_pane_custom_name(second, pane_id))
        }
    }
}

/// Get the display name for a pane.
///
/// Returns `Some(name)` if the pane was found, `None` otherwise.
pub fn get_pane_name(node: &LayoutNode, pane_id: PaneId) -> Option<String> {
    match node {
        LayoutNode::Stack { panes, names, .. } => panes
            .iter()
            .position(|&p| p == pane_id)
            .map(|pos| names.get(pos).cloned().unwrap_or_default()),
        LayoutNode::Split { first, second, .. } => {
            get_pane_name(first, pane_id).or_else(|| get_pane_name(second, pane_id))
        }
    }
}

/// Copy each pane's display name and custom name from `from` onto the same
/// pane in `into`. A pane that `from` does not hold keeps what `into` has.
///
/// A tree built by [`LayoutMode::build_tree`] starts with no names, and the
/// custom name a `PaneRename` sets is stored only in the tree. So every
/// replacement of a live tree must carry them over, or the rename is lost.
pub fn carry_pane_names(from: &LayoutNode, into: &mut LayoutNode) {
    match into {
        LayoutNode::Stack {
            panes,
            names,
            custom_names,
            ..
        } => {
            names.resize(panes.len(), String::new());
            custom_names.resize(panes.len(), None);
            for (pos, &pane) in panes.iter().enumerate() {
                if let Some(custom) = get_pane_custom_name(from, pane) {
                    custom_names[pos] = custom;
                    names[pos] = get_pane_name(from, pane).unwrap_or_default();
                }
            }
        }
        LayoutNode::Split { first, second, .. } => {
            carry_pane_names(from, first);
            carry_pane_names(from, second);
        }
    }
}

/// Check whether a layout node (or any of its descendants) contains the
/// given pane.
fn contains_pane(node: &LayoutNode, pane_id: PaneId) -> bool {
    match node {
        LayoutNode::Stack { panes, .. } => panes.contains(&pane_id),
        LayoutNode::Split { first, second, .. } => {
            contains_pane(first, pane_id) || contains_pane(second, pane_id)
        }
    }
}

// ---------------------------------------------------------------------------
// Layout computation
// ---------------------------------------------------------------------------

/// Compute the screen rectangles for all *active* panes in the layout.
///
/// Walks the layout tree recursively. For Split nodes the available area is
/// divided according to `ratio` and `direction`. Minimum pane sizes (2x2)
/// are enforced.
///
/// NOTE: For more sophisticated constraint solving (e.g., minimum sizes per
/// pane, fixed-size status bars), the cassowary crate can be integrated here.
/// The current implementation uses straightforward ratio-based division with
/// min-size clamping.
pub fn compute_layout(node: &LayoutNode, area: Rect, gap_size: u16) -> Vec<(PaneId, Rect)> {
    log::debug!(
        "layout: compute_layout area={}x{} at ({},{}), gap={}",
        area.width,
        area.height,
        area.x,
        area.y,
        gap_size
    );
    let mut result = Vec::new();
    compute_layout_inner(node, area, gap_size, &mut Vec::new(), &mut result, None);
    result
}

/// The route from the root to a `Split`: `false` takes `first`, `true` takes
/// `second`.
pub type SplitPath = Vec<bool>;

/// A `Split` as [`compute_layout`] laid it out: its own area and the areas its
/// two children were given.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SplitGeom {
    pub path: SplitPath,
    pub direction: Direction,
    pub area: Rect,
    pub first: Rect,
    pub second: Rect,
}

/// Every `Split` of `node`, in pre-order, from the same walk as
/// [`compute_layout`].
pub fn compute_splits(node: &LayoutNode, area: Rect, gap_size: u16) -> Vec<SplitGeom> {
    let mut splits = Vec::new();
    compute_layout_inner(
        node,
        area,
        gap_size,
        &mut Vec::new(),
        &mut Vec::new(),
        Some(&mut splits),
    );
    splits
}

impl SplitGeom {
    /// `(position along the axis, position across it, area start along the
    /// axis, area extent along the axis)` for a point.
    fn axis(&self, x: u16, y: u16) -> (u16, u16, u16, u16) {
        match self.direction {
            Direction::Vertical => (x, y, self.area.x, self.area.width),
            Direction::Horizontal => (y, x, self.area.y, self.area.height),
        }
    }

    /// The first cell of `second` along the axis, and the cell after `first`.
    fn boundary(&self) -> (u16, u16) {
        match self.direction {
            Direction::Vertical => (self.first.x + self.first.width, self.second.x),
            Direction::Horizontal => (self.first.y + self.first.height, self.second.y),
        }
    }

    fn contains_across(&self, across: u16) -> bool {
        let (start, len) = match self.direction {
            Direction::Vertical => (self.area.y, self.area.height),
            Direction::Horizontal => (self.area.x, self.area.width),
        };
        across >= start && across < start + len
    }
}

/// The split whose band holds `(x, y)`. A band runs across the split's whole
/// cross extent, from the last `inset.0` cells of `first` through any gap to
/// the first `inset.1` cells of `second`. The first match in pre-order wins,
/// so at a junction the outer split does.
pub fn split_at(splits: &[SplitGeom], inset: (u16, u16), x: u16, y: u16) -> Option<&SplitGeom> {
    splits.iter().find(|split| {
        let (along, across, _, _) = split.axis(x, y);
        let (end_first, start_second) = split.boundary();
        let lo = end_first.saturating_sub(inset.0);
        let hi = start_second.saturating_add(inset.1);
        split.contains_across(across) && along >= lo && along < hi && lo < hi
    })
}

/// Where along the axis `(x, y)` sits relative to the split's boundary: the
/// cell `first` would end before.
pub fn grab_offset(split: &SplitGeom, x: u16, y: u16) -> i32 {
    let (along, _, _, _) = split.axis(x, y);
    i32::from(along) - i32::from(split.boundary().0)
}

/// The ratio that puts the split's boundary `grab` cells before `(x, y)`,
/// clamped as a keyboard resize is.
pub fn ratio_for(split: &SplitGeom, gap_size: u16, grab: i32, x: u16, y: u16) -> f32 {
    let (along, _, start, extent) = split.axis(x, y);
    let usable = extent.saturating_sub(gap_size);
    if usable == 0 {
        return 0.5;
    }
    let first = (i32::from(along) - grab - i32::from(start)).max(0) as f32;
    (first / f32::from(usable)).clamp(MIN_RATIO, MAX_RATIO)
}

/// Set the ratio of the `Split` at `path`, clamped. `false` when the path does
/// not end on a `Split`.
pub fn set_split_ratio(node: &mut LayoutNode, path: &[bool], ratio: f32) -> bool {
    let mut node = node;
    for &second_side in path {
        match node {
            LayoutNode::Split { first, second, .. } => {
                node = if second_side { second } else { first };
            }
            LayoutNode::Stack { .. } => return false,
        }
    }
    match node {
        LayoutNode::Split { ratio: r, .. } => {
            *r = ratio.clamp(MIN_RATIO, MAX_RATIO);
            true
        }
        LayoutNode::Stack { .. } => false,
    }
}

/// The node at `path`, if every step but the last lands on a `Split`.
pub fn node_at<'a>(node: &'a LayoutNode, path: &[bool]) -> Option<&'a LayoutNode> {
    let mut node = node;
    for &second_side in path {
        match node {
            LayoutNode::Split { first, second, .. } => {
                node = if second_side { second } else { first };
            }
            LayoutNode::Stack { .. } => return None,
        }
    }
    Some(node)
}

/// The ratio of the `Split` at `path`, if the path ends on one.
pub fn split_ratio(node: &LayoutNode, path: &[bool]) -> Option<f32> {
    match node_at(node, path)? {
        LayoutNode::Split { ratio, .. } => Some(*ratio),
        LayoutNode::Stack { .. } => None,
    }
}

/// The size along the split's axis that `ratio` gives its first child.
pub fn split_first_size(split: &SplitGeom, ratio: f32, gap_size: u16) -> u16 {
    let (first, _) = split_rect(split.area, &split.direction, ratio, gap_size);
    match split.direction {
        Direction::Vertical => first.width,
        Direction::Horizontal => first.height,
    }
}

/// The rect of EVERY pane in the layout: each pane of a stack gets its stack's
/// rect, whether it is the painted one or not.
///
/// [`compute_layout`] answers "what is painted where". This answers "what size
/// does each pane run at", which is a different question for a stack's hidden
/// panes. A hidden pane that keeps the size it had when it was last painted is
/// shown at the wrong size the moment any path reveals it, so every member is
/// sized as if it were the one showing.
pub fn compute_stack_member_rects(
    node: &LayoutNode,
    area: Rect,
    gap_size: u16,
) -> Vec<(PaneId, Rect)> {
    let mut out = Vec::new();
    compute_stack_member_rects_inner(node, area, gap_size, &mut out);
    out
}

fn compute_stack_member_rects_inner(
    node: &LayoutNode,
    area: Rect,
    gap_size: u16,
    out: &mut Vec<(PaneId, Rect)>,
) {
    match node {
        LayoutNode::Stack { panes, .. } => out.extend(panes.iter().map(|&p| (p, area))),
        LayoutNode::Split {
            direction,
            ratio,
            first,
            second,
        } => {
            let (first_area, second_area) = split_rect(area, direction, *ratio, gap_size);
            compute_stack_member_rects_inner(first, first_area, gap_size, out);
            compute_stack_member_rects_inner(second, second_area, gap_size, out);
        }
    }
}

fn compute_layout_inner(
    node: &LayoutNode,
    area: Rect,
    gap_size: u16,
    path: &mut SplitPath,
    out: &mut Vec<(PaneId, Rect)>,
    mut splits: Option<&mut Vec<SplitGeom>>,
) {
    match node {
        LayoutNode::Stack { panes, active, .. } => {
            if let Some(&pane_id) = panes.get(*active) {
                out.push((pane_id, area));
            }
        }
        LayoutNode::Split {
            direction,
            ratio,
            first,
            second,
        } => {
            let (first_area, second_area) = split_rect(area, direction, *ratio, gap_size);
            if let Some(splits) = splits.as_deref_mut() {
                splits.push(SplitGeom {
                    path: path.clone(),
                    direction: direction.clone(),
                    area,
                    first: first_area,
                    second: second_area,
                });
            }
            path.push(false);
            compute_layout_inner(
                first,
                first_area,
                gap_size,
                path,
                out,
                splits.as_deref_mut(),
            );
            path.pop();
            path.push(true);
            compute_layout_inner(second, second_area, gap_size, path, out, splits);
            path.pop();
        }
    }
}

/// Divide a rectangle according to a direction and ratio, enforcing minimum
/// pane sizes. When `gap_size > 0`, the gap is subtracted from the available
/// space before dividing. The first child ends before the gap and the second
/// child starts after it.
fn split_rect(area: Rect, direction: &Direction, ratio: f32, gap_size: u16) -> (Rect, Rect) {
    match direction {
        Direction::Vertical => {
            let total = area.width;
            let usable = total.saturating_sub(gap_size);
            let first_width = compute_split_size(usable, ratio);
            let second_width = usable.saturating_sub(first_width);

            let first = Rect {
                x: area.x,
                y: area.y,
                width: first_width,
                height: area.height,
            };
            let second = Rect {
                x: area.x.saturating_add(first_width).saturating_add(gap_size),
                y: area.y,
                width: second_width,
                height: area.height,
            };
            (first, second)
        }
        Direction::Horizontal => {
            let total = area.height;
            let usable = total.saturating_sub(gap_size);
            let first_height = compute_split_size(usable, ratio);
            let second_height = usable.saturating_sub(first_height);

            let first = Rect {
                x: area.x,
                y: area.y,
                width: area.width,
                height: first_height,
            };
            let second = Rect {
                x: area.x,
                y: area.y.saturating_add(first_height).saturating_add(gap_size),
                width: area.width,
                height: second_height,
            };
            (first, second)
        }
    }
}

/// Compute the size of the first child in a split, enforcing minimum sizes.
fn compute_split_size(total: u16, ratio: f32) -> u16 {
    if total < MIN_PANE_SIZE * 2 {
        return total;
    }

    let raw = (f32::from(total) * ratio).round() as u16;
    raw.max(MIN_PANE_SIZE)
        .min(total.saturating_sub(MIN_PANE_SIZE))
}

// ---------------------------------------------------------------------------
// Query helpers
// ---------------------------------------------------------------------------

/// Get all pane IDs in the layout, including hidden (non-active) stacked panes.
pub fn all_pane_ids(node: &LayoutNode) -> Vec<PaneId> {
    let mut result = Vec::new();
    collect_all_pane_ids(node, &mut result);
    result
}

fn collect_all_pane_ids(node: &LayoutNode, out: &mut Vec<PaneId>) {
    match node {
        LayoutNode::Stack { panes, .. } => {
            out.extend(panes);
        }
        LayoutNode::Split { first, second, .. } => {
            collect_all_pane_ids(first, out);
            collect_all_pane_ids(second, out);
        }
    }
}

/// Get the active (visible) pane ID from each stack in the layout.
pub fn active_pane_ids(node: &LayoutNode) -> Vec<PaneId> {
    let mut result = Vec::new();
    collect_active_pane_ids(node, &mut result);
    result
}

fn collect_active_pane_ids(node: &LayoutNode, out: &mut Vec<PaneId>) {
    match node {
        LayoutNode::Stack { panes, active, .. } => {
            if let Some(&pane_id) = panes.get(*active) {
                out.push(pane_id);
            }
        }
        LayoutNode::Split { first, second, .. } => {
            collect_active_pane_ids(first, out);
            collect_active_pane_ids(second, out);
        }
    }
}

/// Find the stack (as a list of pane IDs) that contains the given pane.
pub fn find_stack_for_pane(node: &LayoutNode, pane_id: PaneId) -> Option<Vec<PaneId>> {
    match node {
        LayoutNode::Stack { panes, .. } => {
            if panes.contains(&pane_id) {
                Some(panes.clone())
            } else {
                None
            }
        }
        LayoutNode::Split { first, second, .. } => {
            find_stack_for_pane(first, pane_id).or_else(|| find_stack_for_pane(second, pane_id))
        }
    }
}

/// Find the display name for a given pane by walking the layout tree.
///
/// Returns the name from the `names` vector at the same index as the pane in
/// its stack, or a default empty string if not found.
pub fn find_pane_name(node: &LayoutNode, pane_id: PaneId) -> Option<String> {
    match node {
        LayoutNode::Stack { panes, names, .. } => {
            let idx = panes.iter().position(|&p| p == pane_id)?;
            Some(names.get(idx).cloned().unwrap_or_default())
        }
        LayoutNode::Split { first, second, .. } => {
            find_pane_name(first, pane_id).or_else(|| find_pane_name(second, pane_id))
        }
    }
}

/// Find the stack info for a given pane: (names, pane_ids, active_index).
///
/// Returns `None` if the pane is not found in any stack.
pub fn find_stack_names(
    node: &LayoutNode,
    pane_id: PaneId,
) -> Option<(Vec<String>, Vec<PaneId>, usize)> {
    match node {
        LayoutNode::Stack {
            panes,
            names,
            active,
            ..
        } => {
            if panes.contains(&pane_id) {
                Some((names.clone(), panes.clone(), *active))
            } else {
                None
            }
        }
        LayoutNode::Split { first, second, .. } => {
            find_stack_names(first, pane_id).or_else(|| find_stack_names(second, pane_id))
        }
    }
}

// ---------------------------------------------------------------------------
// Directional focus navigation
// ---------------------------------------------------------------------------

/// Find the neighbor pane when moving in `direction` from `current_pane`.
///
/// Computes all pane rectangles, locates the current pane, then applies the
/// standard i3/sway directional rule: a candidate must lie strictly in the
/// pressed direction, and candidates whose perpendicular extent OVERLAPS the
/// current pane are always preferred over merely diagonal ones. This ensures an
/// aligned neighbor beats a perpendicular-offset one -- a pure center-distance
/// (euclidean) ranking would instead let a wide/tall diagonal neighbor win.
///
/// Ranking works entirely in doubled integer coordinates: `2 * center =
/// 2*origin + size`, so the gate and the distance comparisons are exact and
/// avoid floating point while preserving the same ordering as center math.
pub fn find_neighbor(
    layout: &LayoutNode,
    area: Rect,
    current_pane: PaneId,
    direction: FocusDirection,
    gap_size: u16,
) -> Option<PaneId> {
    let rects = compute_layout(layout, area, gap_size);

    let current_rect = rects.iter().find(|(id, _)| *id == current_pane)?.1;
    // Doubled centers: dc = 2 * center = 2*origin + size (exact integers).
    let dcx = 2 * i32::from(current_rect.x) + i32::from(current_rect.width);
    let dcy = 2 * i32::from(current_rect.y) + i32::from(current_rect.height);

    // Rank key per candidate: (overlap_rank, primary_dist, perp_dist, pane_id).
    // `overlap_rank` is 0 for perpendicular-overlapping candidates and 1
    // otherwise, so overlapping neighbors sort first. Within a group we rank by
    // primary-axis distance, tie-break by perpendicular-axis distance, then by
    // pane id for determinism. The tuple is `Ord`, so `min` picks the winner.
    let winner = rects
        .iter()
        .filter(|(id, _)| *id != current_pane)
        .filter_map(|&(pane_id, rect)| {
            let dpx = 2 * i32::from(rect.x) + i32::from(rect.width);
            let dpy = 2 * i32::from(rect.y) + i32::from(rect.height);

            // Gate: candidate center must be strictly beyond the current center
            // in the pressed direction.
            let in_direction = match direction {
                FocusDirection::Left => dpx < dcx,
                FocusDirection::Right => dpx > dcx,
                FocusDirection::Up => dpy < dcy,
                FocusDirection::Down => dpy > dcy,
            };
            if !in_direction {
                return None;
            }

            // Perpendicular overlap uses rect edges: for Left/Right the
            // perpendicular axis is vertical, for Up/Down it is horizontal.
            let overlaps = match direction {
                FocusDirection::Left | FocusDirection::Right => {
                    rect.y < current_rect.y.saturating_add(current_rect.height)
                        && current_rect.y < rect.y.saturating_add(rect.height)
                }
                FocusDirection::Up | FocusDirection::Down => {
                    rect.x < current_rect.x.saturating_add(current_rect.width)
                        && current_rect.x < rect.x.saturating_add(rect.width)
                }
            };

            // Primary axis = the pressed direction; perpendicular = the other.
            let (primary, perp) = match direction {
                FocusDirection::Left | FocusDirection::Right => {
                    ((dpx - dcx).abs(), (dpy - dcy).abs())
                }
                FocusDirection::Up | FocusDirection::Down => ((dpy - dcy).abs(), (dpx - dcx).abs()),
            };

            let overlap_rank: u8 = if overlaps { 0 } else { 1 };
            Some((overlap_rank, primary, perp, pane_id))
        })
        .min();

    let result = winner.map(|(_, _, _, id)| id);
    // Log the winning candidate's ranking factors so the "why this pane"
    // decision is debuggable: `overlap=true` means it perpendicular-overlaps the
    // current pane (always preferred); `primary`/`perp` are the doubled-integer
    // primary- and perpendicular-axis distances used to rank within a group.
    log::debug!(
        "layout: find_neighbor current_pane={}, direction={:?}, result={:?} (overlap={:?}, primary={:?}, perp={:?})",
        current_pane,
        direction,
        result,
        winner.map(|(rank, ..)| rank == 0),
        winner.map(|(_, primary, ..)| primary),
        winner.map(|(_, _, perp, _)| perp),
    );
    result
}

/// Find the stack containing `pane_id`, returning `(stack_len, index_within_stack)`.
///
/// The index is the position of `pane_id` in the stack's `panes` vector. For a
/// focused/active pane this equals the stack's `active` index (only active panes
/// are visible and thus focusable). Returns `None` if the pane is not present in
/// any stack.
pub fn stack_of(node: &LayoutNode, pane_id: PaneId) -> Option<(usize, usize)> {
    match node {
        LayoutNode::Stack { panes, .. } => panes
            .iter()
            .position(|&p| p == pane_id)
            .map(|idx| (panes.len(), idx)),
        LayoutNode::Split { first, second, .. } => {
            stack_of(first, pane_id).or_else(|| stack_of(second, pane_id))
        }
    }
}

/// Move focus one step in `direction` from `focused`, with zellij-style
/// stack-aware behavior.
///
/// When `focused` sits inside a multi-pane `Stack`:
/// - `Left`/`Up` move to the PREVIOUS stack member if one exists, otherwise
///   fall back to the spatial neighbor (`find_neighbor`) in that direction.
/// - `Right`/`Down` move to the NEXT stack member if one exists, otherwise
///   fall back to the spatial neighbor.
///
/// When `focused` is not in a multi-pane stack, this is a plain spatial
/// `find_neighbor` in `direction`. Stepping within the stack mutates the
/// stack's `active` index (the same operation as `stack_prev`/`stack_next`).
///
/// Returns the pane that should receive focus, or `None` if there is no pane to
/// move to in that direction.
pub fn focus_in_direction(
    node: &mut LayoutNode,
    area: Rect,
    focused: PaneId,
    direction: FocusDirection,
    gap_size: u16,
) -> Option<PaneId> {
    match stack_step(node, focused, &direction) {
        Some(StackStep::Prev) => node.stack_prev(focused),
        Some(StackStep::Next) => node.stack_next(focused),
        None => find_neighbor(node, area, focused, direction, gap_size),
    }
}

/// The pane [`focus_in_direction`] would focus, without moving anything.
pub fn focus_target(
    node: &LayoutNode,
    area: Rect,
    focused: PaneId,
    direction: FocusDirection,
    gap_size: u16,
) -> Option<PaneId> {
    let Some(step) = stack_step(node, focused, &direction) else {
        return find_neighbor(node, area, focused, direction, gap_size);
    };
    let stack = find_stack_for_pane(node, focused)?;
    let idx = stack.iter().position(|&p| p == focused)?;
    let target = match step {
        StackStep::Prev => idx.checked_sub(1)?,
        StackStep::Next => idx + 1,
    };
    stack.get(target).copied()
}

enum StackStep {
    Prev,
    Next,
}

fn stack_step(node: &LayoutNode, focused: PaneId, direction: &FocusDirection) -> Option<StackStep> {
    let (len, idx) = stack_of(node, focused)?;
    if len <= 1 {
        return None;
    }
    match direction {
        FocusDirection::Left | FocusDirection::Up if idx > 0 => Some(StackStep::Prev),
        FocusDirection::Right | FocusDirection::Down if idx < len - 1 => Some(StackStep::Next),
        _ => None,
    }
}

/// Swap the positions of two panes in the layout tree by exchanging their ids
/// wherever they occur in a stack slot. Because pane ids are unique across the
/// tree, each id appears in exactly one slot; after the swap the two panes trade
/// rectangles. If one of the panes lives in a multi-pane stack, only that pane's
/// slot is swapped (the rest of the stack is untouched). Each pane's display
/// name and custom name move with it, because a custom name is never refreshed
/// from the process and would otherwise label the other pane.
///
/// Returns `true` if both panes were found and swapped.
pub fn swap_panes(node: &mut LayoutNode, a: PaneId, b: PaneId) -> bool {
    // Verify both panes exist before mutating anything, so a missing target
    // leaves the tree untouched (the swap is atomic).
    if a == b || !contains_pane(node, a) || !contains_pane(node, b) {
        return false;
    }
    let before = node.clone();
    swap_panes_inner(node, a, b);
    carry_pane_names(&before, node);
    true
}

/// The result of [`swap_in_build_order`]: swap `order[i]` and `order[j]`, then
/// install `mode` and `tree`.
#[derive(Debug)]
pub struct OrderSwap {
    pub i: usize,
    pub j: usize,
    pub mode: LayoutMode,
    pub tree: LayoutNode,
}

/// Swap panes `a` and `b` in the order an automatic layout is built from,
/// so that the layout stays automatic.
///
/// Returns `None` when `mode` is not automatic, when either pane is not in
/// `order`, or when the rebuilt tree does not put each pane where
/// [`swap_panes`] on `shown` would. The last case happens when `shown` is no
/// longer what `mode` builds from `order`. The caller then swaps in the tree
/// and ejects to Custom, because a rebuild would also undo the other changes.
///
/// Master tracks its master slot by pane id, so the slot is swapped together
/// with the order. Otherwise a move into or out of the master slot does not
/// move the pane.
pub fn swap_in_build_order(
    mode: &LayoutMode,
    order: &[PaneId],
    active: PaneId,
    shown: &LayoutNode,
    area: Rect,
    a: PaneId,
    b: PaneId,
) -> Option<OrderSwap> {
    if !mode.is_automatic() || a == b {
        return None;
    }
    let i = order.iter().position(|&p| p == a)?;
    let j = order.iter().position(|&p| p == b)?;
    let mut swapped_order = order.to_vec();
    swapped_order.swap(i, j);
    let mut mode = mode.clone();
    if let LayoutMode::Master(master) = &mut mode {
        master.master_pane = master.master_pane.map(|p| match p {
            p if p == a => b,
            p if p == b => a,
            p => p,
        });
    }
    let tree = mode.build_tree(&swapped_order, active);
    let mut expected = shown.clone();
    if !swap_panes(&mut expected, a, b) {
        return None;
    }
    let geometry = |node: &LayoutNode| {
        let mut rects = compute_layout(node, area, 0);
        rects.sort_by_key(|&(pane, _)| pane);
        rects
    };
    (geometry(&tree) == geometry(&expected)).then_some(OrderSwap { i, j, mode, tree })
}

fn swap_panes_inner(node: &mut LayoutNode, a: PaneId, b: PaneId) {
    match node {
        LayoutNode::Stack { panes, .. } => {
            for p in panes.iter_mut() {
                if *p == a {
                    *p = b;
                } else if *p == b {
                    *p = a;
                }
            }
        }
        LayoutNode::Split { first, second, .. } => {
            swap_panes_inner(first, a, b);
            swap_panes_inner(second, a, b);
        }
    }
}

/// Relocate the focused pane to the given edge of the tab, restructuring the
/// layout tree.
///
/// Used by `PaneMove*` when the focused pane has no spatial neighbor in `dir`
/// (it is already at that edge). Rather than a no-op, the pane's leaf is lifted
/// out of the tree (the remainder collapses as usual) and the whole remaining
/// tree `R` and the focused pane `P` are wrapped in a fresh 0.5-ratio split:
///
/// - `Down`  -> `Split { Horizontal, first: R, second: P }` (P on the bottom)
/// - `Up`    -> `Split { Horizontal, first: P, second: R }` (P on the top)
/// - `Right` -> `Split { Vertical,   first: R, second: P }` (P on the right)
/// - `Left`  -> `Split { Vertical,   first: P, second: R }` (P on the left)
///
/// Returns the restructured tree, or `None` when nothing can be restructured:
/// the pane is not present, is the tab's only pane, or shares a leaf stack with
/// other panes (a multi-pane stack such as Monocle is left untouched).
pub fn relocate_pane_to_edge(
    root: &LayoutNode,
    pane: PaneId,
    dir: FocusDirection,
) -> Option<LayoutNode> {
    // Only relocate a pane that is alone in its leaf stack. Sharing a stack
    // with other panes (e.g. Monocle) must not be exploded into a split.
    let (name, custom_name) = leaf_solo_pane_name(root, pane)?;

    let mut remaining = root.clone();
    // Lift the focused pane out; the remaining tree collapses as usual. If the
    // tree becomes empty the pane was the only one -- nothing to restructure.
    remaining.close_pane(pane)?;

    // Rebuild the moved pane's leaf, preserving its display and custom names.
    let moved = LayoutNode::Stack {
        panes: vec![pane],
        names: vec![name],
        custom_names: vec![custom_name],
        active: 0,
    };

    let (direction, first, second) = match dir {
        FocusDirection::Down => (Direction::Horizontal, remaining, moved),
        FocusDirection::Up => (Direction::Horizontal, moved, remaining),
        FocusDirection::Right => (Direction::Vertical, remaining, moved),
        FocusDirection::Left => (Direction::Vertical, moved, remaining),
    };

    Some(LayoutNode::Split {
        direction,
        ratio: 0.5,
        first: Box::new(first),
        second: Box::new(second),
    })
}

/// If `pane` is alone in its leaf stack, return its `(name, custom_name)`;
/// otherwise `None` (pane not found, or it shares a stack with other panes).
fn leaf_solo_pane_name(node: &LayoutNode, pane: PaneId) -> Option<(String, Option<String>)> {
    match node {
        LayoutNode::Stack {
            panes,
            names,
            custom_names,
            ..
        } => {
            if panes.len() == 1 && panes[0] == pane {
                let name = names.first().cloned().unwrap_or_default();
                let custom = custom_names.first().cloned().unwrap_or(None);
                Some((name, custom))
            } else {
                None
            }
        }
        LayoutNode::Split { first, second, .. } => {
            leaf_solo_pane_name(first, pane).or_else(|| leaf_solo_pane_name(second, pane))
        }
    }
}

/// Move `pane` out of its slot and into the stack holding `target`, as that
/// stack's active pane.
///
/// The pane's display and custom names travel with it. Its old slot is removed
/// exactly as [`LayoutNode::close_pane`] removes a closed pane: a stack that
/// still has other panes keeps them, and an emptied leaf collapses its parent
/// split.
///
/// Returns `false` and leaves the tree untouched when either pane is missing,
/// or when both already share a stack.
pub fn move_pane_into_stack(root: &mut LayoutNode, pane: PaneId, target: PaneId) -> bool {
    let same_stack = find_stack_for_pane(root, pane).is_some_and(|s| s.contains(&target));
    if pane == target || same_stack || !contains_pane(root, target) {
        return false;
    }
    let (Some(name), Some(custom_name)) =
        (get_pane_name(root, pane), get_pane_custom_name(root, pane))
    else {
        return false;
    };
    // Remove before inserting: while the id sits in two stacks, `close_pane`
    // could remove the copy that was just inserted.
    let mut next = root.clone();
    next.close_pane(pane);
    if !next.push_into_stack(target, pane, name, custom_name) {
        return false;
    }
    log::debug!("layout: move_pane_into_stack pane={pane} target={target}");
    *root = next;
    true
}

/// `PaneStackInto*`: move `pane` into the stack of its spatial neighbour in
/// `direction`, chosen by [`find_neighbor`] exactly as `PaneMove*` chooses the
/// pane to swap with.
///
/// Returns `false` and leaves the tree untouched when there is no neighbour in
/// that direction.
pub fn stack_into_neighbor(
    root: &mut LayoutNode,
    area: Rect,
    pane: PaneId,
    direction: FocusDirection,
    gap_size: u16,
) -> bool {
    match find_neighbor(root, area, pane, direction, gap_size) {
        Some(target) => move_pane_into_stack(root, pane, target),
        None => false,
    }
}

/// `PaneUnstack*`: take `pane` out of the stack it shares with other panes and
/// give it its own slot, by splitting that stack's slot on the `direction`
/// side. The split uses the same 0.5 ratio as a manual `PaneSplit*`.
///
/// The pane's display and custom names travel with it. The panes left behind
/// keep their stack, and its active pane is chosen as [`LayoutNode::close_pane`]
/// chooses it for a closed pane.
///
/// Returns `false` and leaves the tree untouched when the pane is missing or is
/// alone in its stack.
pub fn unstack_pane(root: &mut LayoutNode, pane: PaneId, direction: FocusDirection) -> bool {
    let Some(stack) = find_stack_for_pane(root, pane) else {
        return false;
    };
    let Some(&anchor) = stack.iter().find(|&&p| p != pane) else {
        return false;
    };
    let (Some(name), Some(custom_name)) =
        (get_pane_name(root, pane), get_pane_custom_name(root, pane))
    else {
        return false;
    };
    let moved = LayoutNode::Stack {
        panes: vec![pane],
        names: vec![name],
        custom_names: vec![custom_name],
        active: 0,
    };
    let (split, leaf_first) = match direction {
        FocusDirection::Left => (Direction::Vertical, true),
        FocusDirection::Right => (Direction::Vertical, false),
        FocusDirection::Up => (Direction::Horizontal, true),
        FocusDirection::Down => (Direction::Horizontal, false),
    };
    let mut next = root.clone();
    next.close_pane(pane);
    if !next.split_leaf_with(anchor, moved, split, leaf_first) {
        return false;
    }
    log::debug!("layout: unstack_pane pane={pane} direction={direction:?}");
    *root = next;
    true
}

/// What [`shift_in_stack`] did.
#[derive(Debug, PartialEq, Eq)]
pub enum StackShift {
    /// The pane traded places with this pane of its stack.
    Moved(PaneId),
    /// The pane is already at that end of its stack.
    AtEdge,
    /// The pane is missing or alone in its stack.
    NotStacked,
}

/// Move `pane` one place within its stack: toward the start for `Left`,
/// toward the end for `Right`. Its display and custom names move with it, and
/// it stays the stack's active pane. A stack has no vertical order, so `Up`
/// and `Down` always report [`StackShift::AtEdge`] for a stacked pane.
///
/// Leaves the tree untouched unless it returns [`StackShift::Moved`].
pub fn shift_in_stack(
    root: &mut LayoutNode,
    pane: PaneId,
    direction: FocusDirection,
) -> StackShift {
    match root {
        LayoutNode::Stack {
            panes,
            names,
            custom_names,
            active,
        } => {
            let Some(pos) = panes.iter().position(|&p| p == pane) else {
                return StackShift::NotStacked;
            };
            if panes.len() < 2 {
                return StackShift::NotStacked;
            }
            let target = match direction {
                FocusDirection::Left => pos.checked_sub(1),
                FocusDirection::Right => Some(pos + 1).filter(|&i| i < panes.len()),
                FocusDirection::Up | FocusDirection::Down => None,
            };
            let Some(target) = target else {
                return StackShift::AtEdge;
            };
            // `names`/`custom_names` may be shorter than `panes` in a state
            // file written before they existed. Pad them so the swap below
            // cannot index past their end.
            names.resize(panes.len(), String::new());
            custom_names.resize(panes.len(), None);
            panes.swap(pos, target);
            names.swap(pos, target);
            custom_names.swap(pos, target);
            *active = target;
            log::debug!("layout: shift_in_stack pane={pane} {pos} -> {target}");
            StackShift::Moved(panes[pos])
        }
        LayoutNode::Split { first, second, .. } => {
            if contains_pane(first, pane) {
                shift_in_stack(first, pane, direction)
            } else {
                shift_in_stack(second, pane, direction)
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Automatic layout builders
// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_new_stack() {
        let node = LayoutNode::new_stack(1);
        match &node {
            LayoutNode::Stack {
                panes,
                names,
                active,
                ..
            } => {
                assert_eq!(panes, &[1]);
                assert_eq!(names, &[""]);
                assert_eq!(*active, 0);
            }
            _ => panic!("expected Stack"),
        }
    }

    #[test]
    fn test_split_vertical() {
        let mut node = LayoutNode::new_stack(1);
        assert!(node.split_vertical(1, 2));

        match &node {
            LayoutNode::Split {
                direction,
                ratio,
                first,
                second,
            } => {
                assert_eq!(*direction, Direction::Vertical);
                assert!((ratio - 0.5).abs() < f32::EPSILON);
                assert!(matches!(first.as_ref(), LayoutNode::Stack { panes, .. } if panes == &[1]));
                assert!(
                    matches!(second.as_ref(), LayoutNode::Stack { panes, .. } if panes == &[2])
                );
            }
            _ => panic!("expected Split"),
        }
    }

    #[test]
    fn test_split_horizontal() {
        let mut node = LayoutNode::new_stack(1);
        assert!(node.split_horizontal(1, 2));

        match &node {
            LayoutNode::Split { direction, .. } => {
                assert_eq!(*direction, Direction::Horizontal);
            }
            _ => panic!("expected Split"),
        }
    }

    #[test]
    fn test_split_nonexistent_pane() {
        let mut node = LayoutNode::new_stack(1);
        assert!(!node.split_vertical(99, 2));
    }

    #[test]
    fn test_nested_split() {
        let mut node = LayoutNode::new_stack(1);
        assert!(node.split_vertical(1, 2));
        assert!(node.split_horizontal(2, 3));

        let ids = all_pane_ids(&node);
        assert_eq!(ids.len(), 3);
        assert!(ids.contains(&1));
        assert!(ids.contains(&2));
        assert!(ids.contains(&3));
    }

    #[test]
    fn test_compute_layout_single() {
        let node = LayoutNode::new_stack(1);
        let area = Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        };
        let rects = compute_layout(&node, area, 0);
        assert_eq!(rects.len(), 1);
        assert_eq!(rects[0], (1, area));
    }

    #[test]
    fn stack_member_rects_give_hidden_panes_their_stack_rect() {
        let mut node = LayoutNode::new_stack(1);
        node.split_vertical(1, 2);
        node.add_to_stack(2, 3);
        let area = Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        };
        let painted = compute_layout(&node, area, 0);
        let members = compute_stack_member_rects(&node, area, 0);

        let stack_rect = painted
            .iter()
            .find(|(id, _)| *id == 2 || *id == 3)
            .map(|(_, r)| *r)
            .expect("the stack is painted");
        assert_eq!(painted.len(), 2, "only one pane of the stack is painted");
        assert_eq!(members.len(), 3, "every pane gets a rect");
        assert!(members.contains(&(1, painted[0].1)));
        assert!(members.contains(&(2, stack_rect)));
        assert!(members.contains(&(3, stack_rect)));
    }

    #[test]
    fn test_compute_layout_vertical_split() {
        let mut node = LayoutNode::new_stack(1);
        node.split_vertical(1, 2);
        let area = Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        };
        let rects = compute_layout(&node, area, 0);
        assert_eq!(rects.len(), 2);

        let (id1, r1) = rects[0];
        let (id2, r2) = rects[1];
        assert_eq!(id1, 1);
        assert_eq!(id2, 2);
        assert_eq!(r1.x, 0);
        assert_eq!(r1.width, 40);
        assert_eq!(r2.x, 40);
        assert_eq!(r2.width, 40);
        assert_eq!(r1.height, 24);
        assert_eq!(r2.height, 24);
    }

    #[test]
    fn test_compute_layout_horizontal_split() {
        let mut node = LayoutNode::new_stack(1);
        node.split_horizontal(1, 2);
        let area = Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        };
        let rects = compute_layout(&node, area, 0);
        assert_eq!(rects.len(), 2);

        let (_, r1) = rects[0];
        let (_, r2) = rects[1];
        assert_eq!(r1.y, 0);
        assert_eq!(r1.height, 12);
        assert_eq!(r2.y, 12);
        assert_eq!(r2.height, 12);
    }

    #[test]
    fn test_compute_layout_min_size() {
        let node = LayoutNode::Split {
            direction: Direction::Vertical,
            ratio: 0.01,
            first: Box::new(LayoutNode::new_stack(1)),
            second: Box::new(LayoutNode::new_stack(2)),
        };
        let area = Rect {
            x: 0,
            y: 0,
            width: 10,
            height: 10,
        };
        let rects = compute_layout(&node, area, 0);
        assert!(rects[0].1.width >= MIN_PANE_SIZE);
        assert!(rects[1].1.width >= MIN_PANE_SIZE);
    }

    #[test]
    fn test_all_pane_ids() {
        let mut node = LayoutNode::new_stack(1);
        node.split_vertical(1, 2);
        node.add_to_stack(1, 3);

        let ids = all_pane_ids(&node);
        assert_eq!(ids.len(), 3);
        assert!(ids.contains(&1));
        assert!(ids.contains(&2));
        assert!(ids.contains(&3));
    }

    #[test]
    fn test_active_pane_ids() {
        let mut node = LayoutNode::new_stack(1);
        node.split_vertical(1, 2);
        node.add_to_stack(1, 3);

        let active = active_pane_ids(&node);
        assert_eq!(active.len(), 2);
        assert!(active.contains(&3));
        assert!(active.contains(&2));
    }

    #[test]
    fn test_find_stack_for_pane() {
        let mut node = LayoutNode::new_stack(1);
        node.add_to_stack(1, 2);
        node.split_vertical(1, 3);

        let stack = find_stack_for_pane(&node, 2);
        assert!(stack.is_some());
        let panes = stack.unwrap();
        assert!(panes.contains(&1));
        assert!(panes.contains(&2));

        assert!(find_stack_for_pane(&node, 99).is_none());
    }

    #[test]
    fn test_resize() {
        let mut node = LayoutNode::new_stack(1);
        node.split_vertical(1, 2);

        assert!(node.resize(1, Direction::Vertical, 0.1));

        match &node {
            LayoutNode::Split { ratio, .. } => {
                assert!((ratio - 0.6).abs() < f32::EPSILON);
            }
            _ => panic!("expected Split"),
        }
    }

    #[test]
    fn test_resize_clamp() {
        let mut node = LayoutNode::new_stack(1);
        node.split_vertical(1, 2);

        assert!(node.resize(1, Direction::Vertical, 10.0));
        match &node {
            LayoutNode::Split { ratio, .. } => {
                assert!((ratio - MAX_RATIO).abs() < f32::EPSILON);
            }
            _ => panic!("expected Split"),
        }
    }

    #[test]
    fn test_resize_wrong_direction() {
        let mut node = LayoutNode::new_stack(1);
        node.split_vertical(1, 2);

        assert!(!node.resize(1, Direction::Horizontal, 0.1));
    }

    #[test]
    fn test_close_pane_stack_has_others() {
        let mut node = LayoutNode::new_stack(1);
        node.add_to_stack(1, 2);

        let next = node.close_pane(1);
        assert_eq!(next, Some(2));

        match &node {
            LayoutNode::Stack { panes, active, .. } => {
                assert_eq!(panes, &[2]);
                assert_eq!(*active, 0);
            }
            _ => panic!("expected Stack"),
        }
    }

    #[test]
    fn test_close_pane_simplifies_tree() {
        let mut node = LayoutNode::new_stack(1);
        node.split_vertical(1, 2);

        let next = node.close_pane(1);
        assert_eq!(next, Some(2));

        match &node {
            LayoutNode::Stack { panes, .. } => {
                assert_eq!(panes, &[2]);
            }
            _ => panic!("expected Stack after tree simplification"),
        }
    }

    #[test]
    fn test_close_last_pane() {
        let mut node = LayoutNode::new_stack(1);
        let next = node.close_pane(1);
        assert_eq!(next, None);
    }

    #[test]
    fn test_add_to_stack() {
        let mut node = LayoutNode::new_stack(1);
        assert!(node.add_to_stack(1, 2));

        match &node {
            LayoutNode::Stack {
                panes,
                names,
                active,
                ..
            } => {
                assert_eq!(panes, &[1, 2]);
                assert_eq!(names, &["", ""]);
                assert_eq!(*active, 1);
            }
            _ => panic!("expected Stack"),
        }
    }

    #[test]
    fn test_stack_next() {
        let mut node = LayoutNode::new_stack(1);
        node.add_to_stack(1, 2);
        node.add_to_stack(2, 3);

        assert_eq!(node.stack_next(3), Some(1));
        assert_eq!(node.stack_next(1), Some(2));
    }

    #[test]
    fn test_stack_prev() {
        let mut node = LayoutNode::new_stack(1);
        node.add_to_stack(1, 2);
        node.add_to_stack(2, 3);

        assert_eq!(node.stack_prev(1), Some(3));
        assert_eq!(node.stack_prev(3), Some(2));
    }

    #[test]
    fn test_stack_single_pane_cycle() {
        let mut node = LayoutNode::new_stack(1);
        assert_eq!(node.stack_next(1), Some(1));
        assert_eq!(node.stack_prev(1), Some(1));
    }

    #[test]
    fn test_active_pane() {
        let node = LayoutNode::new_stack(42);
        assert_eq!(node.active_pane(), Some(42));
    }

    #[test]
    fn test_find_neighbor_left_right() {
        let mut node = LayoutNode::new_stack(1);
        node.split_vertical(1, 2);
        let area = Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        };

        assert_eq!(
            find_neighbor(&node, area, 1, FocusDirection::Right, 0),
            Some(2)
        );
        assert_eq!(
            find_neighbor(&node, area, 2, FocusDirection::Left, 0),
            Some(1)
        );
        assert_eq!(find_neighbor(&node, area, 1, FocusDirection::Left, 0), None);
        assert_eq!(
            find_neighbor(&node, area, 2, FocusDirection::Right, 0),
            None
        );
    }

    #[test]
    fn test_find_neighbor_up_down() {
        let mut node = LayoutNode::new_stack(1);
        node.split_horizontal(1, 2);
        let area = Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        };

        assert_eq!(
            find_neighbor(&node, area, 1, FocusDirection::Down, 0),
            Some(2)
        );
        assert_eq!(
            find_neighbor(&node, area, 2, FocusDirection::Up, 0),
            Some(1)
        );
    }

    #[test]
    fn test_find_neighbor_grid_prefers_aligned_over_diagonal() {
        // 3-cell Grid: cols = ceil(sqrt(3)) = 2, so the tree is
        // Split{Horizontal, Split{Vertical, Stack0, Stack1}, Stack2}.
        // Over 100x28 the cells are:
        //   0 = TL (0,0,50,14), 1 = TR (50,0,50,14), 2 = BOTTOM (0,14,100,14).
        // From TL going Right, the BOTTOM cell is euclidean-closer than TR, so a
        // center-distance ranking would wrongly pick it. The aligned TR must win.
        let node = GridLayout.build_tree(&[0, 1, 2], 0);
        let area = Rect {
            x: 0,
            y: 0,
            width: 100,
            height: 28,
        };

        assert_eq!(
            find_neighbor(&node, area, 0, FocusDirection::Right, 0),
            Some(1),
            "Right from TL must reach TR, not the diagonally-closer BOTTOM"
        );
        assert_eq!(
            find_neighbor(&node, area, 0, FocusDirection::Down, 0),
            Some(2)
        );
        assert_eq!(
            find_neighbor(&node, area, 1, FocusDirection::Left, 0),
            Some(0)
        );
        assert_eq!(
            find_neighbor(&node, area, 1, FocusDirection::Down, 0),
            Some(2)
        );
        assert_eq!(
            find_neighbor(&node, area, 2, FocusDirection::Left, 0),
            Some(0)
        );
        assert_eq!(
            find_neighbor(&node, area, 2, FocusDirection::Right, 0),
            Some(1)
        );
        // Up from BOTTOM (which overlaps both top cells) may land on either top
        // cell; only membership is guaranteed.
        let up = find_neighbor(&node, area, 2, FocusDirection::Up, 0);
        assert!(
            up == Some(0) || up == Some(1),
            "Up from BOTTOM must reach a top cell, got {up:?}"
        );
    }

    #[test]
    fn test_find_neighbor_2x2_grid() {
        // 2x2 Grid [0,1,2,3]: TL, TR, BL, BR over 100x28.
        //   0 = (0,0,50,14), 1 = (50,0,50,14), 2 = (0,14,50,14), 3 = (50,14,50,14).
        let node = GridLayout.build_tree(&[0, 1, 2, 3], 0);
        let area = Rect {
            x: 0,
            y: 0,
            width: 100,
            height: 28,
        };

        assert_eq!(
            find_neighbor(&node, area, 0, FocusDirection::Right, 0),
            Some(1)
        );
        assert_eq!(
            find_neighbor(&node, area, 0, FocusDirection::Down, 0),
            Some(2)
        );
        assert_eq!(
            find_neighbor(&node, area, 2, FocusDirection::Right, 0),
            Some(3)
        );
        assert_eq!(
            find_neighbor(&node, area, 3, FocusDirection::Up, 0),
            Some(1)
        );
        assert_eq!(
            find_neighbor(&node, area, 3, FocusDirection::Left, 0),
            Some(2)
        );
    }

    #[test]
    fn test_find_neighbor_side_by_side_no_vertical_neighbor() {
        // Two panes split left/right: no up/down neighbor exists.
        let mut node = LayoutNode::new_stack(0);
        node.split_vertical(0, 1);
        let area = Rect {
            x: 0,
            y: 0,
            width: 100,
            height: 28,
        };

        assert_eq!(
            find_neighbor(&node, area, 0, FocusDirection::Right, 0),
            Some(1)
        );
        assert_eq!(
            find_neighbor(&node, area, 1, FocusDirection::Left, 0),
            Some(0)
        );
        assert_eq!(find_neighbor(&node, area, 0, FocusDirection::Down, 0), None);
        assert_eq!(find_neighbor(&node, area, 0, FocusDirection::Up, 0), None);
    }

    #[test]
    fn test_find_neighbor_stacked_no_horizontal_neighbor() {
        // Two panes split top/bottom: no left/right neighbor exists.
        let mut node = LayoutNode::new_stack(0);
        node.split_horizontal(0, 1);
        let area = Rect {
            x: 0,
            y: 0,
            width: 100,
            height: 28,
        };

        assert_eq!(
            find_neighbor(&node, area, 0, FocusDirection::Down, 0),
            Some(1)
        );
        assert_eq!(
            find_neighbor(&node, area, 1, FocusDirection::Up, 0),
            Some(0)
        );
        assert_eq!(
            find_neighbor(&node, area, 0, FocusDirection::Right, 0),
            None
        );
    }

    #[test]
    fn test_compute_layout_vertical_split_with_gaps() {
        let mut node = LayoutNode::new_stack(1);
        node.split_vertical(1, 2);
        let area = Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        };
        let rects = compute_layout(&node, area, 2);
        assert_eq!(rects.len(), 2);

        let (id1, r1) = rects[0];
        let (id2, r2) = rects[1];
        assert_eq!(id1, 1);
        assert_eq!(id2, 2);
        // 80 - 2 gap = 78 usable, split 50/50 = 39 each
        assert_eq!(r1.width, 39);
        assert_eq!(r2.width, 39);
        // First pane starts at 0, second starts at 39 + 2 gap = 41
        assert_eq!(r1.x, 0);
        assert_eq!(r2.x, 41);
    }

    #[test]
    fn test_compute_layout_horizontal_split_with_gaps() {
        let mut node = LayoutNode::new_stack(1);
        node.split_horizontal(1, 2);
        let area = Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        };
        let rects = compute_layout(&node, area, 2);
        assert_eq!(rects.len(), 2);

        let (_, r1) = rects[0];
        let (_, r2) = rects[1];
        // 24 - 2 gap = 22 usable, split 50/50 = 11 each
        assert_eq!(r1.height, 11);
        assert_eq!(r2.height, 11);
        assert_eq!(r1.y, 0);
        assert_eq!(r2.y, 13); // 11 + 2 gap
    }

    #[test]
    fn test_compute_layout_nested_splits_with_gaps() {
        let mut node = LayoutNode::new_stack(1);
        node.split_vertical(1, 2);
        node.split_horizontal(2, 3);
        let area = Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        };
        let rects = compute_layout(&node, area, 1);
        assert_eq!(rects.len(), 3);
        // All rects should have positive dimensions
        for (_, r) in &rects {
            assert!(r.width > 0);
            assert!(r.height > 0);
        }
    }

    #[test]
    fn test_single_pane_no_gaps_applied() {
        let node = LayoutNode::new_stack(1);
        let area = Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        };
        // Even with gap_size > 0, a single pane should occupy the full area
        let rects = compute_layout(&node, area, 5);
        assert_eq!(rects.len(), 1);
        assert_eq!(rects[0], (1, area));
    }

    #[test]
    fn test_gap_with_min_size_enforcement() {
        // Very small area with a large gap -- min pane sizes should be enforced
        let mut node = LayoutNode::new_stack(1);
        node.split_vertical(1, 2);
        let area = Rect {
            x: 0,
            y: 0,
            width: 8,
            height: 10,
        };
        let rects = compute_layout(&node, area, 2);
        assert_eq!(rects.len(), 2);
        // Both panes should still meet minimum size
        assert!(rects[0].1.width >= MIN_PANE_SIZE);
        assert!(rects[1].1.width >= MIN_PANE_SIZE);
    }

    #[test]
    fn test_set_pane_name() {
        let mut node = LayoutNode::new_stack(1);
        node.add_to_stack(1, 2);

        assert!(set_pane_name(&mut node, 1, "bash"));
        assert_eq!(get_pane_name(&node, 1), Some("bash".to_string()));
        // Pane 2 should still have default empty name.
        assert_eq!(get_pane_name(&node, 2), Some(String::new()));
    }

    #[test]
    fn test_set_pane_custom_name() {
        let mut node = LayoutNode::new_stack(1);
        assert!(set_pane_custom_name(&mut node, 1, "my-custom-name"));
        assert_eq!(
            get_pane_custom_name(&node, 1),
            Some(Some("my-custom-name".to_string()))
        );
    }

    #[test]
    fn test_name_sync_on_add_to_stack() {
        let mut node = LayoutNode::new_stack(1);
        set_pane_name(&mut node, 1, "first");
        node.add_to_stack(1, 2);

        match &node {
            LayoutNode::Stack {
                panes,
                names,
                custom_names,
                ..
            } => {
                assert_eq!(panes.len(), 2);
                assert_eq!(names.len(), 2);
                assert_eq!(custom_names.len(), 2);
                assert_eq!(names[0], "first");
                assert_eq!(names[1], ""); // newly added pane gets empty name
            }
            _ => panic!("expected Stack"),
        }
    }

    #[test]
    fn test_name_sync_on_close_pane() {
        let mut node = LayoutNode::new_stack(1);
        node.add_to_stack(1, 2);
        node.add_to_stack(2, 3);
        set_pane_name(&mut node, 1, "first");
        set_pane_name(&mut node, 2, "second");
        set_pane_name(&mut node, 3, "third");

        // Close the middle pane.
        let next = node.close_pane(2);
        assert!(next.is_some());

        match &node {
            LayoutNode::Stack {
                panes,
                names,
                custom_names,
                ..
            } => {
                assert_eq!(panes.len(), 2);
                assert_eq!(names.len(), 2);
                assert_eq!(custom_names.len(), 2);
                assert_eq!(panes, &[1, 3]);
                assert_eq!(names, &["first", "third"]);
            }
            _ => panic!("expected Stack"),
        }
    }

    #[test]
    fn test_serialization_roundtrip() {
        let mut node = LayoutNode::new_stack(1);
        node.split_vertical(1, 2);
        node.add_to_stack(1, 3);

        let json = serde_json::to_string(&node).expect("serialize");
        let deserialized: LayoutNode = serde_json::from_str(&json).expect("deserialize");

        let original_ids = all_pane_ids(&node);
        let deser_ids = all_pane_ids(&deserialized);
        assert_eq!(original_ids, deser_ids);
    }

    // -----------------------------------------------------------------------
    // LayoutAlgorithm / LayoutMode tests
    // -----------------------------------------------------------------------

    // BSP tests

    #[test]
    fn test_bsp_single_pane() {
        let tree = BspLayout.build_tree(&[1], 1);
        assert!(matches!(tree, LayoutNode::Stack { ref panes, .. } if panes == &[1]));
    }

    #[test]
    fn test_bsp_two_panes() {
        let tree = BspLayout.build_tree(&[1, 2], 1);
        match &tree {
            LayoutNode::Split {
                direction,
                ratio,
                first,
                second,
            } => {
                assert_eq!(*direction, Direction::Vertical);
                assert!((ratio - 0.5).abs() < f32::EPSILON);
                assert!(matches!(first.as_ref(), LayoutNode::Stack { panes, .. } if panes == &[1]));
                assert!(
                    matches!(second.as_ref(), LayoutNode::Stack { panes, .. } if panes == &[2])
                );
            }
            _ => panic!("expected Split"),
        }
    }

    #[test]
    fn test_bsp_three_panes() {
        let tree = BspLayout.build_tree(&[1, 2, 3], 1);
        // Should be: Split(V, Stack(1), Split(H, Stack(2), Stack(3)))
        match &tree {
            LayoutNode::Split {
                direction,
                first,
                second,
                ..
            } => {
                assert_eq!(*direction, Direction::Vertical);
                assert!(matches!(first.as_ref(), LayoutNode::Stack { panes, .. } if panes == &[1]));
                match second.as_ref() {
                    LayoutNode::Split {
                        direction: d2,
                        first: f2,
                        second: s2,
                        ..
                    } => {
                        assert_eq!(*d2, Direction::Horizontal);
                        assert!(
                            matches!(f2.as_ref(), LayoutNode::Stack { panes, .. } if panes == &[2])
                        );
                        assert!(
                            matches!(s2.as_ref(), LayoutNode::Stack { panes, .. } if panes == &[3])
                        );
                    }
                    _ => panic!("expected inner Split"),
                }
            }
            _ => panic!("expected Split"),
        }
    }

    #[test]
    fn test_bsp_five_panes() {
        let tree = BspLayout.build_tree(&[1, 2, 3, 4, 5], 1);
        let all = all_pane_ids(&tree);
        assert_eq!(all.len(), 5);
        for id in 1..=5 {
            assert!(all.contains(&id));
        }
    }

    // Master tests

    #[test]
    fn test_master_single_pane() {
        let tree = MasterLayout::default().build_tree(&[1], 1);
        assert!(matches!(tree, LayoutNode::Stack { ref panes, .. } if panes == &[1]));
    }

    #[test]
    fn test_master_two_panes() {
        let layout = MasterLayout::default();
        let tree = layout.build_tree(&[1, 2], 1);
        match &tree {
            LayoutNode::Split {
                direction,
                ratio,
                first,
                second,
            } => {
                assert_eq!(*direction, Direction::Vertical);
                assert!((ratio - 0.6).abs() < f32::EPSILON);
                assert!(matches!(first.as_ref(), LayoutNode::Stack { panes, .. } if panes == &[1]));
                assert!(
                    matches!(second.as_ref(), LayoutNode::Stack { panes, .. } if panes == &[2])
                );
            }
            _ => panic!("expected Split"),
        }
    }

    #[test]
    fn test_master_three_panes() {
        let layout = MasterLayout::default();
        let tree = layout.build_tree(&[1, 2, 3], 1);
        // Should be: Split(V, left_col(2), Split(V, master(1), right_col(3)))
        let all = all_pane_ids(&tree);
        assert_eq!(all.len(), 3);
        assert!(all.contains(&1));
        assert!(all.contains(&2));
        assert!(all.contains(&3));
    }

    #[test]
    fn test_master_five_panes() {
        let layout = MasterLayout::default();
        let tree = layout.build_tree(&[1, 2, 3, 4, 5], 1);
        let all = all_pane_ids(&tree);
        assert_eq!(all.len(), 5);
        for id in 1..=5 {
            assert!(all.contains(&id));
        }
    }

    const MASTER_POSITIONS: [MasterPosition; 3] = [
        MasterPosition::Center,
        MasterPosition::Left,
        MasterPosition::Right,
    ];

    #[test]
    fn a_side_master_is_full_height_at_60_percent_with_one_even_column_beside_it() {
        for position in [MasterPosition::Left, MasterPosition::Right] {
            for chosen in [None, Some(3)] {
                let layout = MasterLayout {
                    master_pane: chosen,
                    position,
                    ..MasterLayout::default()
                };
                for n in 2..=6u64 {
                    let panes: Vec<PaneId> = (1..=n).collect();
                    let master = chosen.filter(|id| *id <= n).unwrap_or(1);
                    let column: Vec<PaneId> =
                        panes.iter().copied().filter(|&p| p != master).collect();
                    for (w, h) in [(120u16, 60u16), (101, 47), (83, 31)] {
                        let label = format!("{} n={n} {w}x{h} {chosen:?}", layout.name());
                        let area = Rect {
                            x: 0,
                            y: 0,
                            width: w,
                            height: h,
                        };
                        let rects = compute_layout(&layout.build_tree(&panes, 1), area, 0);
                        assert_eq!(rects.len() as u64, n, "{label}");
                        let of = |id: PaneId| {
                            rects
                                .iter()
                                .find(|(p, _)| *p == id)
                                .unwrap_or_else(|| panic!("{label}: pane {id}"))
                                .1
                        };

                        let m = of(master);
                        let master_width = (0.6 * f64::from(w)).round() as u16;
                        assert_eq!((m.width, m.y, m.height), (master_width, 0, h), "{label}");
                        let column_x = match position {
                            MasterPosition::Left => {
                                assert_eq!(m.x, 0, "{label}");
                                master_width
                            }
                            _ => {
                                assert_eq!(m.x + m.width, w, "{label}");
                                0
                            }
                        };

                        let mut y = 0;
                        for &id in &column {
                            let r = of(id);
                            assert_eq!(
                                (r.x, r.width, r.y),
                                (column_x, w - master_width, y),
                                "{label}: pane {id}"
                            );
                            y += r.height;
                        }
                        assert_eq!(y, h, "{label}: the column fills the height");
                        let heights = || column.iter().map(|&id| of(id).height);
                        assert!(
                            heights().max().unwrap() - heights().min().unwrap() <= 1,
                            "{label}: {:?}",
                            heights().collect::<Vec<_>>()
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn a_lone_pane_fills_every_master_layout() {
        for position in MASTER_POSITIONS {
            let tree = MasterLayout::at(position).build_tree(&[7], 7);
            assert!(matches!(tree, LayoutNode::Stack { ref panes, .. } if panes == &[7]));
        }
    }

    #[test]
    fn a_side_master_that_closed_gives_the_slot_to_the_first_pane() {
        let area = Rect {
            x: 0,
            y: 0,
            width: 100,
            height: 30,
        };
        let layout = MasterLayout {
            master_pane: Some(99),
            ..MasterLayout::at(MasterPosition::Left)
        };
        let rects = compute_layout(&layout.build_tree(&[4, 2, 3], 2), area, 0);
        assert_eq!(rects[0].0, 4);
        assert_eq!(rects[0].1.width, 60);
    }

    #[test]
    fn a_switch_between_master_layouts_keeps_the_master_and_its_ratio() {
        let chosen = LayoutMode::Master(MasterLayout {
            master_pane: Some(3),
            master_ratio: 0.7,
            position: MasterPosition::Left,
        });
        for position in MASTER_POSITIONS {
            match LayoutMode::Master(MasterLayout::at(position)).keeping_master_of(&chosen) {
                LayoutMode::Master(m) => {
                    assert_eq!(
                        (m.master_pane, m.master_ratio, m.position),
                        (Some(3), 0.7, position)
                    );
                }
                other => panic!("expected a master layout, got {}", other.name()),
            }
        }
    }

    #[test]
    fn a_switch_from_another_layout_starts_with_no_chosen_master() {
        let left = LayoutMode::Master(MasterLayout::at(MasterPosition::Left));
        match left.keeping_master_of(&LayoutMode::Grid(GridLayout)) {
            LayoutMode::Master(m) => assert_eq!(m.master_pane, None),
            other => panic!("expected a master layout, got {}", other.name()),
        }
        let chosen = LayoutMode::Master(MasterLayout {
            master_pane: Some(3),
            ..MasterLayout::default()
        });
        let grid = LayoutMode::Grid(GridLayout).keeping_master_of(&chosen);
        assert_eq!(grid.name(), "grid");
    }

    #[test]
    fn every_master_position_survives_serialization() {
        for position in MASTER_POSITIONS {
            let mode = LayoutMode::Master(MasterLayout {
                master_pane: Some(5),
                ..MasterLayout::at(position)
            });
            let json = serde_json::to_string(&mode).expect("serialize");
            match serde_json::from_str(&json).expect("deserialize") {
                LayoutMode::Master(m) => {
                    assert_eq!((m.master_pane, m.position), (Some(5), position), "{json}");
                }
                other => panic!("expected a master layout, got {}", other.name()),
            }
        }
    }

    /// A build that predates `position` reads the same `Master` variant.
    /// Another variant name would fail its whole `state.json`.
    #[test]
    fn a_side_master_is_saved_under_the_master_variant() {
        let mode = LayoutMode::Master(MasterLayout::at(MasterPosition::Left));
        let json = serde_json::to_value(&mode).expect("serialize");
        assert!(json.get("Master").is_some(), "{json}");
    }

    const NOTHING_ENABLED: EnabledLayouts = EnabledLayouts {
        bsp: false,
        master: false,
        master_left: false,
        master_right: false,
        monocle: false,
        grid: false,
        columns: false,
        rows: false,
    };

    #[test]
    fn each_layouts_key_removes_exactly_its_own_layout() {
        let all = EnabledLayouts::default().automatic_names();
        assert_eq!(all.len(), 8);
        for name in &all {
            let enabled: EnabledLayouts =
                toml::from_str(&format!("{name} = false")).expect("config");
            let left: Vec<String> = all.iter().filter(|n| *n != name).cloned().collect();
            assert_eq!(enabled.automatic_names(), left);

            let mut cycle = cycle_names(&enabled, LayoutMode::Custom(CustomLayout), 8);
            assert_eq!(cycle.pop().as_ref(), left.first(), "{name} off: it wraps");
            assert_eq!(cycle, left, "{name} off");
        }
    }

    #[test]
    fn each_layouts_key_enabled_alone_is_the_layout_the_cycle_and_the_fallback_give() {
        for mode in LayoutMode::automatic_modes() {
            let name = mode.name();
            let keys: String = LayoutMode::automatic_modes()
                .iter()
                .map(|key| format!("{} = {}\n", key.name(), key.name() == name))
                .collect();
            let only: EnabledLayouts = toml::from_str(&keys).expect("config");
            assert_eq!(only.automatic_names(), [name], "{name} alone");
            assert_eq!(
                LayoutMode::Custom(CustomLayout).next_enabled(&only).name(),
                name,
                "{name} alone: the cycle"
            );
            for other in LayoutMode::automatic_modes() {
                assert_eq!(
                    only.or_first(other.clone()).name(),
                    name,
                    "{name} alone: or_first({})",
                    other.name()
                );
            }
        }
    }

    #[test]
    fn one_enabled_master_layout_keeps_the_cycle_on_itself() {
        let enabled = EnabledLayouts {
            master_left: true,
            ..NOTHING_ENABLED
        };
        assert_eq!(
            cycle_names(&enabled, LayoutMode::default(), 3),
            ["master_left", "master_left", "master_left"]
        );
        assert!(
            LayoutMode::Master(MasterLayout::at(MasterPosition::Left)).is_last_enabled(&enabled)
        );
    }

    #[test]
    fn the_last_enabled_layout_can_be_a_side_master() {
        let enabled = EnabledLayouts {
            bsp: true,
            master: true,
            master_left: true,
            ..NOTHING_ENABLED
        };
        assert!(
            LayoutMode::Master(MasterLayout::at(MasterPosition::Left)).is_last_enabled(&enabled)
        );
        assert!(!LayoutMode::Master(MasterLayout::default()).is_last_enabled(&enabled));
    }

    // Monocle tests

    #[test]
    fn test_monocle_all_panes_in_single_stack() {
        let tree = MonocleLayout.build_tree(&[1, 2, 3], 2);
        match &tree {
            LayoutNode::Stack { panes, active, .. } => {
                assert_eq!(panes, &[1, 2, 3]);
                assert_eq!(*active, 1); // pane 2 is at index 1
            }
            _ => panic!("expected Stack"),
        }
    }

    #[test]
    fn test_monocle_active_pane_not_found_defaults_to_zero() {
        let tree = MonocleLayout.build_tree(&[1, 2, 3], 99);
        match &tree {
            LayoutNode::Stack { active, .. } => {
                assert_eq!(*active, 0);
            }
            _ => panic!("expected Stack"),
        }
    }

    // Mode cycling tests

    #[test]
    fn test_layout_mode_cycling() {
        let mode = LayoutMode::default();
        assert!(matches!(mode, LayoutMode::Bsp(_)));

        let mode = mode.next();
        assert_eq!(mode.name(), "master");

        let mode = mode.next();
        assert_eq!(mode.name(), "master_left");

        let mode = mode.next();
        assert_eq!(mode.name(), "master_right");

        let mode = mode.next();
        assert!(matches!(mode, LayoutMode::Monocle(_)));

        let mode = mode.next();
        assert!(matches!(mode, LayoutMode::Grid(_)));

        let mode = mode.next();
        assert!(matches!(mode, LayoutMode::Columns(_)));

        let mode = mode.next();
        assert!(matches!(mode, LayoutMode::Rows(_)));

        let mode = mode.next();
        assert!(matches!(mode, LayoutMode::Bsp(_)));
    }

    #[test]
    fn test_layout_mode_custom_cycles_to_bsp() {
        let mode = LayoutMode::Custom(CustomLayout);
        let mode = mode.next();
        assert!(matches!(mode, LayoutMode::Bsp(_)));
    }

    #[test]
    fn test_layout_mode_is_automatic() {
        assert!(LayoutMode::Bsp(BspLayout).is_automatic());
        assert!(LayoutMode::Master(MasterLayout::default()).is_automatic());
        assert!(LayoutMode::Monocle(MonocleLayout).is_automatic());
        assert!(!LayoutMode::Custom(CustomLayout).is_automatic());
    }

    // Grid layout tests

    /// Count the leaf stacks and collect their panes.
    fn grid_leaves(node: &LayoutNode) -> Vec<PaneId> {
        // Every Grid cell is a single-pane stack, so `all_pane_ids` yields one
        // id per leaf and its length equals the leaf count.
        all_pane_ids(node)
    }

    #[test]
    fn test_grid_pane_counts() {
        for n in 1..=9usize {
            let panes: Vec<PaneId> = (1..=n as PaneId).collect();
            let tree = GridLayout.build_tree(&panes, panes[0]);

            let leaves = grid_leaves(&tree);
            assert_eq!(leaves.len(), n, "n={n}: leaf count must equal pane count");

            let mut got = leaves.clone();
            got.sort_unstable();
            let mut want = panes.clone();
            want.sort_unstable();
            assert_eq!(got, want, "n={n}: every pane must appear exactly once");
        }
    }

    #[test]
    fn test_grid_shape() {
        // n=2 -> single row of two columns: one Vertical split of two stacks.
        let tree = GridLayout.build_tree(&[1, 2], 1);
        match &tree {
            LayoutNode::Split {
                direction,
                first,
                second,
                ..
            } => {
                assert_eq!(*direction, Direction::Vertical);
                assert!(matches!(first.as_ref(), LayoutNode::Stack { panes, .. } if panes == &[1]));
                assert!(
                    matches!(second.as_ref(), LayoutNode::Stack { panes, .. } if panes == &[2])
                );
            }
            _ => panic!("n=2: expected a single Vertical split"),
        }

        // n=4 -> 2x2: outer Horizontal split of two rows, each an inner
        // Vertical split of two stacks.
        let tree = GridLayout.build_tree(&[1, 2, 3, 4], 1);
        match &tree {
            LayoutNode::Split {
                direction,
                first,
                second,
                ..
            } => {
                assert_eq!(
                    *direction,
                    Direction::Horizontal,
                    "n=4: rows split Horizontal"
                );
                for (row, expected) in [(first, [1, 2]), (second, [3, 4])] {
                    match row.as_ref() {
                        LayoutNode::Split {
                            direction,
                            first,
                            second,
                            ..
                        } => {
                            assert_eq!(
                                *direction,
                                Direction::Vertical,
                                "n=4: columns split Vertical"
                            );
                            assert!(
                                matches!(first.as_ref(), LayoutNode::Stack { panes, .. } if panes == &[expected[0]])
                            );
                            assert!(
                                matches!(second.as_ref(), LayoutNode::Stack { panes, .. } if panes == &[expected[1]])
                            );
                        }
                        _ => panic!("n=4: each row must be a Vertical split"),
                    }
                }
            }
            _ => panic!("n=4: expected an outer Horizontal split"),
        }

        // n=3 -> two rows (2 then 1): outer Horizontal split, first row a
        // Vertical split of two, second row a single stack.
        let tree = GridLayout.build_tree(&[1, 2, 3], 1);
        match &tree {
            LayoutNode::Split {
                direction,
                first,
                second,
                ..
            } => {
                assert_eq!(
                    *direction,
                    Direction::Horizontal,
                    "n=3: rows split Horizontal"
                );
                match first.as_ref() {
                    LayoutNode::Split {
                        direction,
                        first,
                        second,
                        ..
                    } => {
                        assert_eq!(*direction, Direction::Vertical);
                        assert!(
                            matches!(first.as_ref(), LayoutNode::Stack { panes, .. } if panes == &[1])
                        );
                        assert!(
                            matches!(second.as_ref(), LayoutNode::Stack { panes, .. } if panes == &[2])
                        );
                    }
                    _ => panic!("n=3: first row must be a Vertical split of two"),
                }
                assert!(
                    matches!(second.as_ref(), LayoutNode::Stack { panes, .. } if panes == &[3]),
                    "n=3: second row must be a single-pane stack"
                );
            }
            _ => panic!("n=3: expected an outer Horizontal split"),
        }
    }

    #[test]
    fn test_grid_is_automatic() {
        assert!(LayoutMode::Grid(GridLayout).is_automatic());
    }

    #[test]
    fn test_layout_next_includes_grid() {
        let mode = LayoutMode::Monocle(MonocleLayout).next();
        assert!(matches!(mode, LayoutMode::Grid(_)));
        let mode = mode.next();
        assert!(matches!(mode, LayoutMode::Columns(_)));
    }

    #[test]
    fn test_layout_next_columns_then_rows_then_bsp() {
        let mode = LayoutMode::Grid(GridLayout).next();
        assert!(matches!(mode, LayoutMode::Columns(_)));
        let mode = mode.next();
        assert!(matches!(mode, LayoutMode::Rows(_)));
        let mode = mode.next();
        assert!(matches!(mode, LayoutMode::Bsp(_)));
        assert!(LayoutMode::Columns(ColumnsLayout).is_automatic());
        assert!(LayoutMode::Rows(RowsLayout).is_automatic());
    }

    fn split_directions(node: &LayoutNode, out: &mut Vec<Direction>) {
        if let LayoutNode::Split {
            direction,
            first,
            second,
            ..
        } = node
        {
            out.push(direction.clone());
            split_directions(first, out);
            split_directions(second, out);
        }
    }

    fn assert_line_layout(mode: &LayoutMode, direction: Direction) {
        for n in [1u64, 2, 3, 5] {
            let panes: Vec<PaneId> = (1..=n).collect();
            let node = mode.build_tree(&panes, 1);
            assert_eq!(
                all_pane_ids(&node),
                panes,
                "{} n={n}: leaf order",
                mode.name()
            );
            let mut dirs = Vec::new();
            split_directions(&node, &mut dirs);
            assert_eq!(
                dirs.len() as u64,
                n - 1,
                "{} n={n}: split count",
                mode.name()
            );
            assert!(
                dirs.iter().all(|d| *d == direction),
                "{} n={n}: every split must be {direction:?}, got {dirs:?}",
                mode.name()
            );

            // 120x60 divides evenly by every n; 101x47 does not. Gap 0 is what
            // `build_composite` passes.
            for (w, h) in [(120u16, 60u16), (101, 47)] {
                let area = Rect {
                    x: 0,
                    y: 0,
                    width: w,
                    height: h,
                };
                let rects = compute_layout(&node, area, 0);
                let ids: Vec<PaneId> = rects.iter().map(|(id, _)| *id).collect();
                assert_eq!(ids, panes);
                let (along, across, full_along, full_across) = match direction {
                    Direction::Vertical => (
                        rects.iter().map(|(_, r)| r.width).collect::<Vec<_>>(),
                        rects.iter().map(|(_, r)| r.height).collect::<Vec<_>>(),
                        w,
                        h,
                    ),
                    Direction::Horizontal => (
                        rects.iter().map(|(_, r)| r.height).collect(),
                        rects.iter().map(|(_, r)| r.width).collect(),
                        h,
                        w,
                    ),
                };
                assert!(
                    across.iter().all(|&a| a == full_across),
                    "{} n={n} {w}x{h}: every pane spans the full cross axis, got {across:?}",
                    mode.name()
                );
                let min = *along.iter().min().unwrap();
                let max = *along.iter().max().unwrap();
                assert!(
                    max - min <= 1,
                    "{} n={n} {w}x{h}: sizes must be equal within 1, got {along:?}",
                    mode.name()
                );
                assert_eq!(
                    along.iter().sum::<u16>(),
                    full_along,
                    "{} n={n} {w}x{h}: panes must fill the axis",
                    mode.name()
                );
            }
        }
    }

    fn cycle_names(enabled: &EnabledLayouts, from: LayoutMode, steps: usize) -> Vec<String> {
        let mut mode = from;
        (0..steps)
            .map(|_| {
                mode = mode.next_enabled(enabled);
                mode.name().to_string()
            })
            .collect()
    }

    const FULL_CYCLE_FROM_BSP: [&str; 8] = [
        "master",
        "master_left",
        "master_right",
        "monocle",
        "grid",
        "columns",
        "rows",
        "bsp",
    ];

    #[test]
    fn test_next_enabled_with_everything_enabled_is_next() {
        assert_eq!(
            cycle_names(&EnabledLayouts::default(), LayoutMode::default(), 8),
            FULL_CYCLE_FROM_BSP
        );
    }

    #[test]
    fn test_next_enabled_skips_disabled_layouts() {
        let enabled = EnabledLayouts {
            master: false,
            grid: false,
            ..EnabledLayouts::default()
        };
        assert_eq!(
            cycle_names(&enabled, LayoutMode::default(), 6),
            [
                "master_left",
                "master_right",
                "monocle",
                "columns",
                "rows",
                "bsp"
            ]
        );
        assert_eq!(
            cycle_names(&enabled, LayoutMode::Custom(CustomLayout), 1),
            ["bsp"]
        );
        // A mode that is itself disabled still moves on to the next enabled one.
        assert_eq!(
            cycle_names(&enabled, LayoutMode::Grid(GridLayout), 1),
            ["columns"]
        );
    }

    #[test]
    fn test_next_enabled_with_one_layout_stays_on_it() {
        let enabled = EnabledLayouts {
            rows: true,
            ..NOTHING_ENABLED
        };
        assert_eq!(
            cycle_names(&enabled, LayoutMode::default(), 3),
            ["rows", "rows", "rows"]
        );
        assert!(LayoutMode::Rows(RowsLayout).is_last_enabled(&enabled));
    }

    #[test]
    fn test_next_enabled_with_everything_disabled_cycles_everything() {
        let none = NOTHING_ENABLED;
        assert!(none.none_enabled());
        assert_eq!(
            cycle_names(&none, LayoutMode::default(), 8),
            FULL_CYCLE_FROM_BSP
        );
        assert!(matches!(
            none.or_first(LayoutMode::default()),
            LayoutMode::Bsp(_)
        ));
    }

    #[test]
    fn test_is_last_enabled_follows_the_last_enabled_layout() {
        let all = EnabledLayouts::default();
        assert!(LayoutMode::Rows(RowsLayout).is_last_enabled(&all));
        assert!(!LayoutMode::Grid(GridLayout).is_last_enabled(&all));
        assert!(!LayoutMode::Custom(CustomLayout).is_last_enabled(&all));
        let no_rows = EnabledLayouts { rows: false, ..all };
        assert!(LayoutMode::Columns(ColumnsLayout).is_last_enabled(&no_rows));
        assert!(!LayoutMode::Grid(GridLayout).is_last_enabled(&no_rows));
    }

    #[test]
    fn test_or_first_falls_back_to_the_first_enabled_layout() {
        let no_bsp = EnabledLayouts {
            bsp: false,
            ..EnabledLayouts::default()
        };
        assert!(matches!(
            no_bsp.or_first(LayoutMode::default()),
            LayoutMode::Master(_)
        ));
        assert!(matches!(
            no_bsp.or_first(LayoutMode::Grid(GridLayout)),
            LayoutMode::Grid(_)
        ));
        assert!(matches!(
            no_bsp.or_first(LayoutMode::Custom(CustomLayout)),
            LayoutMode::Custom(_)
        ));
    }

    #[test]
    fn test_columns_layout_equal_widths_side_by_side() {
        assert_line_layout(&LayoutMode::Columns(ColumnsLayout), Direction::Vertical);
        assert_eq!(LayoutMode::Columns(ColumnsLayout).name(), "columns");
    }

    #[test]
    fn test_rows_layout_equal_heights_stacked() {
        assert_line_layout(&LayoutMode::Rows(RowsLayout), Direction::Horizontal);
        assert_eq!(LayoutMode::Rows(RowsLayout).name(), "rows");
    }

    // -----------------------------------------------------------------------
    // Task 2.7: Stacks treated as atomic in BSP and Master
    // -----------------------------------------------------------------------

    #[test]
    fn test_bsp_stacks_are_atomic() {
        // Each PaneId in the input becomes exactly one Stack leaf
        let panes = vec![10, 20, 30];
        let tree = BspLayout.build_tree(&panes, 10);
        // Verify we get exactly 3 active pane IDs (one per input)
        let active = active_pane_ids(&tree);
        assert_eq!(active.len(), 3);
        assert!(active.contains(&10));
        assert!(active.contains(&20));
        assert!(active.contains(&30));
        // Verify total pane count equals active count (no hidden panes — each is a single-pane stack)
        let all = all_pane_ids(&tree);
        assert_eq!(all.len(), 3);
    }

    #[test]
    fn test_master_stacks_are_atomic() {
        let panes = vec![10, 20, 30, 40];
        let layout = MasterLayout {
            master_pane: None,
            ..MasterLayout::default()
        };
        let tree = layout.build_tree(&panes, 10);
        let active = active_pane_ids(&tree);
        assert_eq!(active.len(), 4);
        let all = all_pane_ids(&tree);
        assert_eq!(all.len(), 4);
    }

    // -----------------------------------------------------------------------
    // Task 4.2: Tests for PaneNew in each layout mode
    // -----------------------------------------------------------------------

    #[test]
    fn test_bsp_incremental_pane_add() {
        // Simulate adding panes one by one via PaneNew
        let mut pane_order = vec![1];
        let tree1 = BspLayout.build_tree(&pane_order, 1);
        assert_eq!(active_pane_ids(&tree1), vec![1]);

        pane_order.push(2);
        let tree2 = BspLayout.build_tree(&pane_order, 2);
        let active2 = active_pane_ids(&tree2);
        assert_eq!(active2.len(), 2);

        pane_order.push(3);
        let tree3 = BspLayout.build_tree(&pane_order, 3);
        let active3 = active_pane_ids(&tree3);
        assert_eq!(active3.len(), 3);
    }

    #[test]
    fn test_master_incremental_pane_add() {
        let layout = MasterLayout {
            master_pane: None,
            ..MasterLayout::default()
        };
        let mut pane_order = vec![1];

        // 1 pane: single stack
        let tree1 = layout.build_tree(&pane_order, 1);
        assert_eq!(active_pane_ids(&tree1), vec![1]);

        // 2 panes: vertical split
        pane_order.push(2);
        let tree2 = layout.build_tree(&pane_order, 2);
        assert_eq!(active_pane_ids(&tree2).len(), 2);

        // 3 panes: three columns
        pane_order.push(3);
        let tree3 = layout.build_tree(&pane_order, 3);
        assert_eq!(active_pane_ids(&tree3).len(), 3);

        // 4 panes: still three columns, one side has 2
        pane_order.push(4);
        let tree4 = layout.build_tree(&pane_order, 4);
        assert_eq!(active_pane_ids(&tree4).len(), 4);
    }

    // -----------------------------------------------------------------------
    // Master slot identity: the master is tracked by pane id, so adding or
    // closing panes must never hand the master slot to a different pane.
    // -----------------------------------------------------------------------

    /// Extract the pane occupying the master slot of a Master-layout tree.
    ///
    /// For 2 panes the master is the root split's `first`; for 3+ panes the
    /// root's `second` is itself a split whose `first` is the master (the
    /// center column between the left and right side columns).
    fn master_slot_pane(tree: &LayoutNode, pane_count: usize) -> PaneId {
        fn stack_pane(node: &LayoutNode) -> PaneId {
            match node {
                LayoutNode::Stack { panes, active, .. } => panes[*active],
                LayoutNode::Split { .. } => panic!("expected a stack in the master slot"),
            }
        }
        match tree {
            LayoutNode::Stack { .. } => stack_pane(tree),
            LayoutNode::Split { first, second, .. } => {
                if pane_count <= 2 {
                    stack_pane(first)
                } else {
                    match second.as_ref() {
                        LayoutNode::Split { first: inner, .. } => stack_pane(inner),
                        LayoutNode::Stack { .. } => panic!("expected inner split for 3+ panes"),
                    }
                }
            }
        }
    }

    #[test]
    fn test_master_new_pane_does_not_become_master() {
        let layout = MasterLayout {
            master_pane: Some(2),
            ..MasterLayout::default()
        };
        let mut pane_order = vec![1, 2, 3];
        let tree = layout.build_tree(&pane_order, 2);
        assert_eq!(master_slot_pane(&tree, pane_order.len()), 2);

        // A newly created pane is appended; the master slot must not move.
        pane_order.push(4);
        let tree = layout.build_tree(&pane_order, 4);
        assert_eq!(master_slot_pane(&tree, pane_order.len()), 2);
    }

    #[test]
    fn test_master_survives_close_then_add() {
        // Regression: SetMaster on the last pane, then close a pane, then
        // create a new one. The new pane used to inherit the master slot
        // because the master was tracked by index.
        let layout = MasterLayout {
            master_pane: Some(30),
            ..MasterLayout::default()
        };
        let pane_order = vec![10, 20, 30];
        let tree = layout.build_tree(&pane_order, 30);
        assert_eq!(master_slot_pane(&tree, pane_order.len()), 30);

        // Close pane 10.
        let pane_order = vec![20, 30];
        let tree = layout.build_tree(&pane_order, 30);
        assert_eq!(master_slot_pane(&tree, pane_order.len()), 30);

        // Create a new pane 40.
        let pane_order = vec![20, 30, 40];
        let tree = layout.build_tree(&pane_order, 40);
        let master = master_slot_pane(&tree, pane_order.len());
        assert_eq!(master, 30);
        assert_ne!(master, 40, "the new pane must not become master");
    }

    #[test]
    fn test_master_falls_back_when_master_closed() {
        // The master pane is gone: fall back to the first pane deterministically.
        let layout = MasterLayout {
            master_pane: Some(99),
            ..MasterLayout::default()
        };
        let pane_order = vec![1, 2, 3];
        let tree = layout.build_tree(&pane_order, 1);
        assert_eq!(master_slot_pane(&tree, pane_order.len()), 1);
    }

    #[test]
    fn test_master_layout_deserializes_legacy_state() {
        // Sessions persisted before the master became id-tracked still carry
        // `master_idx`; it is ignored and `master_pane` defaults to `None`.
        let old: MasterLayout =
            serde_json::from_str(r#"{"master_idx":2,"master_ratio":0.6}"#).expect("deserialize");
        assert_eq!(old.master_pane, None);
        assert!((old.master_ratio - 0.6).abs() < f32::EPSILON);
        assert_eq!(old.position, MasterPosition::Center);
    }

    #[test]
    fn test_monocle_incremental_pane_add() {
        let mut pane_order = vec![1];
        let tree1 = MonocleLayout.build_tree(&pane_order, 1);
        // Monocle: all panes in one stack, only active is visible
        assert_eq!(active_pane_ids(&tree1), vec![1]);
        assert_eq!(all_pane_ids(&tree1), vec![1]);

        pane_order.push(2);
        let tree2 = MonocleLayout.build_tree(&pane_order, 1);
        // Only 1 active (the focused one), but 2 total
        assert_eq!(active_pane_ids(&tree2).len(), 1);
        assert_eq!(all_pane_ids(&tree2).len(), 2);

        pane_order.push(3);
        let tree3 = MonocleLayout.build_tree(&pane_order, 2);
        assert_eq!(active_pane_ids(&tree3).len(), 1);
        assert_eq!(all_pane_ids(&tree3).len(), 3);
    }

    #[test]
    fn test_custom_build_tree_fallback() {
        // Custom mode's build_tree delegates to BSP as a fallback
        let panes = vec![1, 2, 3];
        let custom_tree = CustomLayout.build_tree(&panes, 1);
        let bsp_tree = BspLayout.build_tree(&panes, 1);
        // Both should produce the same active pane set
        assert_eq!(active_pane_ids(&custom_tree), active_pane_ids(&bsp_tree));
    }

    // -----------------------------------------------------------------------
    // Stack-aware directional focus (zellij behavior) + pane swap
    // -----------------------------------------------------------------------

    #[test]
    fn test_stack_of() {
        // | P1 | Stack[P2 | P3] | with P3 active.
        let mut node = LayoutNode::new_stack(1);
        node.split_vertical(1, 2);
        node.add_to_stack(2, 3);
        // P1 is a lone stack.
        assert_eq!(stack_of(&node, 1), Some((1, 0)));
        // P2 is index 0 of the 2-pane stack, P3 is index 1.
        assert_eq!(stack_of(&node, 2), Some((2, 0)));
        assert_eq!(stack_of(&node, 3), Some((2, 1)));
        // Unknown pane.
        assert_eq!(stack_of(&node, 99), None);
    }

    #[test]
    fn test_focus_in_direction_stack_aware_left() {
        // | P1 | Stack[P2 | P3] | with P3 active/focused.
        let mut node = LayoutNode::new_stack(1);
        node.split_vertical(1, 2);
        node.add_to_stack(2, 3); // stack [2, 3], active -> pane 3
        let area = Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        };

        // Focused on P3 (last stack member): Left steps to the PREVIOUS member P2.
        let f = focus_in_direction(&mut node, area, 3, FocusDirection::Left, 0);
        assert_eq!(f, Some(2));

        // Now focused on P2 (first stack member): Left exhausts the stack and
        // falls back to the spatial neighbor P1.
        let f = focus_in_direction(&mut node, area, 2, FocusDirection::Left, 0);
        assert_eq!(f, Some(1));
    }

    #[test]
    fn test_focus_in_direction_stack_aware_right() {
        // | P1 | Stack[P2 | P3] | with P2 active/focused.
        let mut node = LayoutNode::new_stack(1);
        node.split_vertical(1, 2);
        node.add_to_stack(2, 3);
        node.stack_prev(3); // make P2 active
        let area = Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        };

        // Focused on P2 (first stack member): Right steps to the NEXT member P3.
        let f = focus_in_direction(&mut node, area, 2, FocusDirection::Right, 0);
        assert_eq!(f, Some(3));

        // Now focused on P3 (last stack member): Right exhausts the stack and,
        // with no spatial neighbor to the right, returns None.
        let f = focus_in_direction(&mut node, area, 3, FocusDirection::Right, 0);
        assert_eq!(f, None);
    }

    #[test]
    fn focus_target_in_monocle_steps_through_the_stack_and_never_wraps() {
        let node = LayoutMode::Monocle(MonocleLayout).build_tree(&[1, 2], 2);
        let area = Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        };
        assert_eq!(
            focus_target(&node, area, 2, FocusDirection::Left, 0),
            Some(1)
        );
        assert_eq!(focus_target(&node, area, 1, FocusDirection::Left, 0), None);
        assert_eq!(
            focus_target(&node, area, 1, FocusDirection::Right, 0),
            Some(2)
        );
        assert_eq!(focus_target(&node, area, 2, FocusDirection::Right, 0), None);
    }

    #[test]
    fn focus_target_agrees_with_focus_in_direction_in_every_layout() {
        let area = Rect {
            x: 0,
            y: 0,
            width: 120,
            height: 35,
        };
        let modes = LayoutMode::automatic_modes();
        let dirs = [
            FocusDirection::Left,
            FocusDirection::Right,
            FocusDirection::Up,
            FocusDirection::Down,
        ];
        let mut checked = 0;
        for mode in &modes {
            for n in 1..=5u32 {
                let panes: Vec<PaneId> = (1..=n).map(u64::from).collect();
                for &focused in &panes {
                    let node = mode.build_tree(&panes, focused);
                    for dir in &dirs {
                        let predicted = focus_target(&node, area, focused, dir.clone(), 0);
                        let mut moved = node.clone();
                        let actual = focus_in_direction(&mut moved, area, focused, dir.clone(), 0);
                        assert_eq!(
                            predicted,
                            actual,
                            "{} with {n} panes, focus {focused}, {dir:?}",
                            mode.name()
                        );
                        checked += usize::from(actual.is_some());
                    }
                }
            }
        }
        assert!(
            checked > 0,
            "no case had a neighbour, so nothing was compared"
        );
    }

    #[test]
    fn test_focus_in_direction_non_stack_is_spatial() {
        // | P1 | P2 | — no multi-pane stack, plain spatial navigation.
        let mut node = LayoutNode::new_stack(1);
        node.split_vertical(1, 2);
        let area = Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        };
        assert_eq!(
            focus_in_direction(&mut node, area, 1, FocusDirection::Right, 0),
            Some(2)
        );
        assert_eq!(
            focus_in_direction(&mut node, area, 2, FocusDirection::Left, 0),
            Some(1)
        );
        assert_eq!(
            focus_in_direction(&mut node, area, 1, FocusDirection::Left, 0),
            None
        );
    }

    #[test]
    fn test_swap_panes_exchanges_positions() {
        // | P1 | P2 | — P1 on the left, P2 on the right.
        let mut node = LayoutNode::new_stack(1);
        node.split_vertical(1, 2);
        let area = Rect {
            x: 0,
            y: 0,
            width: 80,
            height: 24,
        };

        let rects = compute_layout(&node, area, 0);
        assert_eq!(rects.iter().find(|(id, _)| *id == 1).unwrap().1.x, 0);
        assert_eq!(rects.iter().find(|(id, _)| *id == 2).unwrap().1.x, 40);

        assert!(swap_panes(&mut node, 1, 2));

        // After the swap the ids trade slots: P2 on the left, P1 on the right.
        let rects = compute_layout(&node, area, 0);
        assert_eq!(rects.iter().find(|(id, _)| *id == 2).unwrap().1.x, 0);
        assert_eq!(rects.iter().find(|(id, _)| *id == 1).unwrap().1.x, 40);
    }

    #[test]
    fn test_swap_panes_not_found_or_identical() {
        let mut node = LayoutNode::new_stack(1);
        node.split_vertical(1, 2);
        // Target does not exist -> no swap.
        assert!(!swap_panes(&mut node, 1, 99));
        // Same pane -> no swap.
        assert!(!swap_panes(&mut node, 1, 1));
        // Layout unchanged.
        assert_eq!(all_pane_ids(&node), vec![1, 2]);
    }

    #[test]
    fn test_swap_panes_into_stack_member() {
        // | P1 | Stack[P2 | P3] | ; swap P1 with stack member P3.
        let mut node = LayoutNode::new_stack(1);
        node.split_vertical(1, 2);
        node.add_to_stack(2, 3); // stack [2, 3]
        assert!(swap_panes(&mut node, 1, 3));
        // The lone left leaf now holds P3; the stack holds [2, 1].
        assert_eq!(find_stack_for_pane(&node, 3), Some(vec![3]));
        assert_eq!(find_stack_for_pane(&node, 1), Some(vec![2, 1]));
    }

    #[test]
    fn swap_panes_moves_names_with_the_panes() {
        let mut node = LayoutNode::new_stack(1);
        node.split_vertical(1, 2);
        node.add_to_stack(2, 3); // | P1 | Stack[P2 | P3] |
        set_pane_custom_name(&mut node, 1, "one");
        set_pane_name(&mut node, 1, "one");
        set_pane_custom_name(&mut node, 3, "three");
        set_pane_name(&mut node, 3, "three");

        // Across two stacks.
        assert!(swap_panes(&mut node, 1, 2));
        assert_eq!(get_pane_custom_name(&node, 1), Some(Some("one".into())));
        assert_eq!(get_pane_custom_name(&node, 2), Some(None));
        assert_eq!(get_pane_name(&node, 1).as_deref(), Some("one"));

        // Within one stack, which now holds [1, 3].
        assert!(swap_panes(&mut node, 1, 3));
        assert_eq!(find_stack_for_pane(&node, 1), Some(vec![3, 1]));
        assert_eq!(get_pane_custom_name(&node, 1), Some(Some("one".into())));
        assert_eq!(get_pane_custom_name(&node, 3), Some(Some("three".into())));
        assert_eq!(get_pane_name(&node, 3).as_deref(), Some("three"));
    }

    /// Two panes side by side: pane 1 (A) on the left, pane 2 (B) on the right.
    fn side_by_side() -> LayoutNode {
        LayoutNode::Split {
            direction: Direction::Vertical,
            ratio: 0.5,
            first: Box::new(LayoutNode::new_stack(1)),
            second: Box::new(LayoutNode::new_stack(2)),
        }
    }

    #[test]
    fn test_relocate_down_stacks_below() {
        // Move pane 2 (B, right) Down -> horizontal split, A on top, B below.
        let tree = relocate_pane_to_edge(&side_by_side(), 2, FocusDirection::Down)
            .expect("relocate should restructure");
        match tree {
            LayoutNode::Split {
                direction,
                first,
                second,
                ..
            } => {
                assert_eq!(direction, Direction::Horizontal);
                assert!(matches!(*first, LayoutNode::Stack { ref panes, .. } if panes == &[1]));
                assert!(matches!(*second, LayoutNode::Stack { ref panes, .. } if panes == &[2]));
            }
            _ => panic!("expected Split"),
        }
    }

    #[test]
    fn test_relocate_up_stacks_above() {
        // Move pane 2 (B) Up -> horizontal split, B on top, A below.
        let tree = relocate_pane_to_edge(&side_by_side(), 2, FocusDirection::Up)
            .expect("relocate should restructure");
        match tree {
            LayoutNode::Split {
                direction,
                first,
                second,
                ..
            } => {
                assert_eq!(direction, Direction::Horizontal);
                assert!(matches!(*first, LayoutNode::Stack { ref panes, .. } if panes == &[2]));
                assert!(matches!(*second, LayoutNode::Stack { ref panes, .. } if panes == &[1]));
            }
            _ => panic!("expected Split"),
        }
    }

    #[test]
    fn test_relocate_right_moves_to_right_edge() {
        // Move pane 1 (A, left) Right -> vertical split, remaining (2) first,
        // relocated pane 1 on the right.
        let tree = relocate_pane_to_edge(&side_by_side(), 1, FocusDirection::Right)
            .expect("relocate should restructure");
        match tree {
            LayoutNode::Split {
                direction,
                first,
                second,
                ..
            } => {
                assert_eq!(direction, Direction::Vertical);
                assert!(matches!(*first, LayoutNode::Stack { ref panes, .. } if panes == &[2]));
                assert!(matches!(*second, LayoutNode::Stack { ref panes, .. } if panes == &[1]));
            }
            _ => panic!("expected Split"),
        }
    }

    #[test]
    fn test_relocate_left_moves_to_left_edge() {
        // Move pane 2 (B, right) Left -> vertical split, relocated pane 2 first,
        // remaining (1) on the right.
        let tree = relocate_pane_to_edge(&side_by_side(), 2, FocusDirection::Left)
            .expect("relocate should restructure");
        match tree {
            LayoutNode::Split {
                direction,
                first,
                second,
                ..
            } => {
                assert_eq!(direction, Direction::Vertical);
                assert!(matches!(*first, LayoutNode::Stack { ref panes, .. } if panes == &[2]));
                assert!(matches!(*second, LayoutNode::Stack { ref panes, .. } if panes == &[1]));
            }
            _ => panic!("expected Split"),
        }
    }

    #[test]
    fn test_relocate_three_pane_right_edge() {
        // Split { Vertical, 1, Split { Horizontal, 2, 3 } }; move pane 3 Right.
        let tree = LayoutNode::Split {
            direction: Direction::Vertical,
            ratio: 0.5,
            first: Box::new(LayoutNode::new_stack(1)),
            second: Box::new(LayoutNode::Split {
                direction: Direction::Horizontal,
                ratio: 0.5,
                first: Box::new(LayoutNode::new_stack(2)),
                second: Box::new(LayoutNode::new_stack(3)),
            }),
        };
        let out = relocate_pane_to_edge(&tree, 3, FocusDirection::Right)
            .expect("relocate should restructure");
        match out {
            LayoutNode::Split {
                direction,
                first,
                second,
                ..
            } => {
                assert_eq!(direction, Direction::Vertical);
                // Pane 3 sits alone on the right edge.
                assert!(matches!(*second, LayoutNode::Stack { ref panes, .. } if panes == &[3]));
                // The left subtree still contains both 1 and 2.
                let left_ids = active_pane_ids(&first);
                assert!(left_ids.contains(&1));
                assert!(left_ids.contains(&2));
                assert!(!left_ids.contains(&3));
            }
            _ => panic!("expected Split"),
        }
    }

    #[test]
    fn test_relocate_single_pane_returns_none() {
        let tree = LayoutNode::new_stack(1);
        assert!(relocate_pane_to_edge(&tree, 1, FocusDirection::Down).is_none());
        assert!(relocate_pane_to_edge(&tree, 1, FocusDirection::Up).is_none());
        assert!(relocate_pane_to_edge(&tree, 1, FocusDirection::Left).is_none());
        assert!(relocate_pane_to_edge(&tree, 1, FocusDirection::Right).is_none());
    }

    #[test]
    fn test_relocate_multi_pane_stack_returns_none() {
        // A Monocle-like multi-pane stack must not be exploded into a split.
        let tree = LayoutNode::Stack {
            panes: vec![1, 2],
            names: vec![String::new(); 2],
            custom_names: vec![None; 2],
            active: 0,
        };
        assert!(relocate_pane_to_edge(&tree, 1, FocusDirection::Down).is_none());
    }

    #[test]
    fn test_relocate_preserves_custom_name() {
        // Pane 2 carries a custom name; after relocation the moved leaf keeps it.
        let tree = LayoutNode::Split {
            direction: Direction::Vertical,
            ratio: 0.5,
            first: Box::new(LayoutNode::new_stack(1)),
            second: Box::new(LayoutNode::Stack {
                panes: vec![2],
                names: vec![String::new()],
                custom_names: vec![Some("mine".to_string())],
                active: 0,
            }),
        };
        let out = relocate_pane_to_edge(&tree, 2, FocusDirection::Up)
            .expect("relocate should restructure");
        match out {
            LayoutNode::Split { first, .. } => match *first {
                LayoutNode::Stack {
                    panes,
                    custom_names,
                    ..
                } => {
                    assert_eq!(panes, vec![2]);
                    assert_eq!(custom_names, vec![Some("mine".to_string())]);
                }
                _ => panic!("expected moved leaf as first"),
            },
            _ => panic!("expected Split"),
        }
    }

    const AREA: Rect = Rect {
        x: 0,
        y: 0,
        width: 80,
        height: 24,
    };

    /// | 1 | 2 |
    /// |   | 3 |
    fn left_and_right_column() -> LayoutNode {
        LayoutNode::Split {
            direction: Direction::Vertical,
            ratio: 0.5,
            first: Box::new(LayoutNode::new_stack(1)),
            second: Box::new(LayoutNode::Split {
                direction: Direction::Horizontal,
                ratio: 0.5,
                first: Box::new(LayoutNode::new_stack(2)),
                second: Box::new(LayoutNode::new_stack(3)),
            }),
        }
    }

    fn rect_of(node: &LayoutNode, pane: PaneId) -> Option<Rect> {
        compute_layout(node, AREA, 0)
            .into_iter()
            .find(|(id, _)| *id == pane)
            .map(|(_, r)| r)
    }

    #[test]
    fn stack_into_left_takes_the_neighbours_slot_and_collapses_its_own() {
        let mut node = left_and_right_column();
        let left_slot = rect_of(&node, 1).unwrap();

        assert!(stack_into_neighbor(
            &mut node,
            AREA,
            3,
            FocusDirection::Left,
            0
        ));

        assert_eq!(find_stack_for_pane(&node, 3), Some(vec![1, 3]));
        assert_eq!(rect_of(&node, 3), Some(left_slot));
        assert_eq!(
            rect_of(&node, 1),
            None,
            "the target is hidden behind the mover"
        );
        // The right column's split collapsed, so pane 2 fills the whole column.
        assert_eq!(rect_of(&node, 2).unwrap().height, AREA.height);
        assert_eq!(active_pane_ids(&node), vec![3, 2]);
    }

    #[test]
    fn stack_into_up_joins_the_pane_above() {
        let mut node = left_and_right_column();
        assert!(stack_into_neighbor(
            &mut node,
            AREA,
            3,
            FocusDirection::Up,
            0
        ));
        assert_eq!(find_stack_for_pane(&node, 3), Some(vec![2, 3]));
        assert_eq!(all_pane_ids(&node), vec![1, 2, 3]);
        assert_eq!(rect_of(&node, 3).unwrap().height, AREA.height);
    }

    #[test]
    fn stack_into_from_a_multi_pane_stack_leaves_the_rest_behind() {
        let mut node = left_and_right_column();
        node.add_to_stack(3, 4);
        assert!(stack_into_neighbor(
            &mut node,
            AREA,
            4,
            FocusDirection::Left,
            0
        ));

        assert_eq!(find_stack_for_pane(&node, 4), Some(vec![1, 4]));
        assert_eq!(find_stack_for_pane(&node, 3), Some(vec![3]));
        assert_eq!(active_pane_ids(&node), vec![4, 2, 3]);
    }

    #[test]
    fn stack_into_keeps_a_sane_active_in_the_source_stack() {
        // Source stack [3, 4, 5] with 4 active: after 4 leaves, 5 slides into
        // index 1 and stays the visible pane.
        let mut node = left_and_right_column();
        node.add_to_stack(3, 4);
        node.add_to_stack(3, 5);
        node.stack_prev(5);
        assert!(move_pane_into_stack(&mut node, 4, 1));
        assert_eq!(
            find_stack_names(&node, 3).map(|(_, panes, active)| (panes, active)),
            Some((vec![3, 5], 1))
        );
    }

    #[test]
    fn stack_into_without_a_neighbour_changes_nothing() {
        let mut node = left_and_right_column();
        let before = format!("{node:?}");
        assert!(!stack_into_neighbor(
            &mut node,
            AREA,
            1,
            FocusDirection::Left,
            0
        ));
        assert!(!stack_into_neighbor(
            &mut node,
            AREA,
            2,
            FocusDirection::Right,
            0
        ));
        assert!(!stack_into_neighbor(
            &mut node,
            AREA,
            3,
            FocusDirection::Down,
            0
        ));
        assert_eq!(format!("{node:?}"), before);

        let mut lone = LayoutNode::new_stack(1);
        assert!(!stack_into_neighbor(
            &mut lone,
            AREA,
            1,
            FocusDirection::Up,
            0
        ));
        assert_eq!(all_pane_ids(&lone), vec![1]);
    }

    #[test]
    fn stack_into_the_same_stack_or_a_missing_pane_changes_nothing() {
        let mut node = left_and_right_column();
        node.add_to_stack(1, 4);
        let before = format!("{node:?}");
        assert!(!move_pane_into_stack(&mut node, 4, 1));
        assert!(!move_pane_into_stack(&mut node, 4, 4));
        assert!(!move_pane_into_stack(&mut node, 4, 99));
        assert!(!move_pane_into_stack(&mut node, 99, 2));
        assert_eq!(format!("{node:?}"), before);
    }

    #[test]
    fn stack_into_carries_names_in_lockstep() {
        let mut node = left_and_right_column();
        set_pane_name(&mut node, 1, "one");
        set_pane_name(&mut node, 3, "three");
        set_pane_custom_name(&mut node, 3, "mine");

        assert!(move_pane_into_stack(&mut node, 3, 1));

        match &node {
            LayoutNode::Split { first, .. } => match first.as_ref() {
                LayoutNode::Stack {
                    panes,
                    names,
                    custom_names,
                    active,
                } => {
                    assert_eq!(panes, &vec![1, 3]);
                    assert_eq!(names, &vec!["one".to_string(), "three".to_string()]);
                    assert_eq!(custom_names, &vec![None, Some("mine".to_string())]);
                    assert_eq!(*active, 1);
                }
                other => panic!("expected the target stack, got {other:?}"),
            },
            other => panic!("expected Split, got {other:?}"),
        }
    }

    /// | 1 | 2,3 |  with pane 3 the right stack's active pane.
    fn left_and_right_stack() -> LayoutNode {
        let mut node = LayoutNode::Split {
            direction: Direction::Vertical,
            ratio: 0.5,
            first: Box::new(LayoutNode::new_stack(1)),
            second: Box::new(LayoutNode::new_stack(2)),
        };
        node.add_to_stack(2, 3);
        node
    }

    fn right_child(node: &LayoutNode) -> &LayoutNode {
        match node {
            LayoutNode::Split { second, .. } => second,
            other => panic!("expected Split, got {other:?}"),
        }
    }

    #[test]
    fn unstack_down_puts_the_pane_below_the_rest_of_its_stack() {
        let mut node = left_and_right_stack();
        let slot = rect_of(&node, 3).unwrap();

        assert!(unstack_pane(&mut node, 3, FocusDirection::Down));

        match right_child(&node) {
            LayoutNode::Split {
                direction,
                ratio,
                first,
                second,
            } => {
                assert_eq!(*direction, Direction::Horizontal);
                assert_eq!(*ratio, 0.5);
                assert_eq!(all_pane_ids(first), vec![2]);
                assert_eq!(all_pane_ids(second), vec![3]);
            }
            other => panic!("expected the stack's slot to split, got {other:?}"),
        }
        let (top, bottom) = (rect_of(&node, 2).unwrap(), rect_of(&node, 3).unwrap());
        assert_eq!((top.x, top.width), (slot.x, slot.width));
        assert_eq!((bottom.x, bottom.width), (slot.x, slot.width));
        assert!(bottom.y > top.y);
        assert_eq!(active_pane_ids(&node), vec![1, 2, 3]);
    }

    #[test]
    fn unstack_in_each_direction_orders_the_split() {
        let cases = [
            (FocusDirection::Left, Direction::Vertical, vec![3], vec![2]),
            (FocusDirection::Right, Direction::Vertical, vec![2], vec![3]),
            (FocusDirection::Up, Direction::Horizontal, vec![3], vec![2]),
            (
                FocusDirection::Down,
                Direction::Horizontal,
                vec![2],
                vec![3],
            ),
        ];
        for (dir, want_dir, want_first, want_second) in cases {
            let mut node = left_and_right_stack();
            assert!(unstack_pane(&mut node, 3, dir.clone()), "{dir:?}");
            match right_child(&node) {
                LayoutNode::Split {
                    direction,
                    first,
                    second,
                    ..
                } => {
                    assert_eq!(*direction, want_dir, "{dir:?}");
                    assert_eq!(all_pane_ids(first), want_first, "{dir:?}");
                    assert_eq!(all_pane_ids(second), want_second, "{dir:?}");
                }
                other => panic!("{dir:?}: expected Split, got {other:?}"),
            }
            assert_eq!(all_pane_ids(&node).len(), 3, "{dir:?}");
        }
    }

    #[test]
    fn unstack_keeps_the_showing_pane_active_and_names_aligned() {
        // Stack [2, 3, 4] showing 4; unstacking 3 must leave [2, 4] showing 4.
        let mut node = left_and_right_stack();
        node.add_to_stack(2, 4);
        set_pane_name(&mut node, 2, "two");
        set_pane_name(&mut node, 3, "three");
        set_pane_name(&mut node, 4, "four");
        set_pane_custom_name(&mut node, 4, "mine");

        assert!(unstack_pane(&mut node, 3, FocusDirection::Right));

        match find_stack_names(&node, 2) {
            Some((names, panes, active)) => {
                assert_eq!(panes, vec![2, 4]);
                assert_eq!(names, vec!["two".to_string(), "four".to_string()]);
                assert_eq!(panes[active], 4);
            }
            None => panic!("the remaining stack disappeared"),
        }
        assert_eq!(
            get_pane_custom_name(&node, 4),
            Some(Some("mine".to_string()))
        );
        assert_eq!(get_pane_custom_name(&node, 2), Some(None));
    }

    #[test]
    fn unstack_of_the_showing_pane_shows_a_neighbour() {
        let mut node = left_and_right_stack();
        node.add_to_stack(2, 4);
        assert!(unstack_pane(&mut node, 4, FocusDirection::Up));
        let (_, panes, active) = find_stack_names(&node, 2).unwrap();
        assert_eq!(panes, vec![2, 3]);
        assert_eq!(panes[active], 3);
        assert_eq!(active_pane_ids(&node), vec![1, 4, 3]);
    }

    #[test]
    fn unstack_carries_the_movers_names() {
        let mut node = left_and_right_stack();
        set_pane_name(&mut node, 3, "three");
        set_pane_custom_name(&mut node, 3, "mine");

        assert!(unstack_pane(&mut node, 3, FocusDirection::Left));

        assert_eq!(find_stack_for_pane(&node, 3), Some(vec![3]));
        assert_eq!(get_pane_name(&node, 3), Some("three".to_string()));
        assert_eq!(
            get_pane_custom_name(&node, 3),
            Some(Some("mine".to_string()))
        );
    }

    #[test]
    fn unstack_alone_or_missing_changes_nothing() {
        let mut node = left_and_right_stack();
        let before = format!("{node:?}");
        assert!(!unstack_pane(&mut node, 1, FocusDirection::Right));
        assert!(!unstack_pane(&mut node, 99, FocusDirection::Down));
        assert_eq!(format!("{node:?}"), before);

        let mut lone = LayoutNode::new_stack(1);
        assert!(!unstack_pane(&mut lone, 1, FocusDirection::Left));
        assert_eq!(
            format!("{lone:?}"),
            format!("{:?}", LayoutNode::new_stack(1))
        );
    }

    #[test]
    fn unstack_undoes_stack_into() {
        let mut node = left_and_right_column();
        assert!(stack_into_neighbor(
            &mut node,
            AREA,
            3,
            FocusDirection::Up,
            0
        ));
        assert!(unstack_pane(&mut node, 3, FocusDirection::Down));
        assert_eq!(rect_of(&node, 2), rect_of(&left_and_right_column(), 2));
        assert_eq!(rect_of(&node, 3), rect_of(&left_and_right_column(), 3));
    }

    /// | 1 | 2,3,4 |  named `two`/`three`/`four`, with 3 custom-named `mine`
    /// and showing.
    fn left_and_three_stack() -> LayoutNode {
        let mut node = left_and_right_stack();
        node.add_to_stack(3, 4);
        set_pane_name(&mut node, 2, "two");
        set_pane_name(&mut node, 3, "three");
        set_pane_name(&mut node, 4, "four");
        set_pane_custom_name(&mut node, 3, "mine");
        assert_eq!(node.stack_prev(4), Some(3));
        node
    }

    fn stack_state(node: &LayoutNode) -> (Vec<PaneId>, Vec<String>, Vec<Option<String>>, usize) {
        match right_child(node) {
            LayoutNode::Stack {
                panes,
                names,
                custom_names,
                active,
            } => (panes.clone(), names.clone(), custom_names.clone(), *active),
            other => panic!("expected the right stack, got {other:?}"),
        }
    }

    #[test]
    fn shift_left_moves_the_pane_and_its_names_one_place() {
        let mut node = left_and_three_stack();
        assert_eq!(
            shift_in_stack(&mut node, 3, FocusDirection::Left),
            StackShift::Moved(2)
        );
        let (panes, names, custom, active) = stack_state(&node);
        assert_eq!(panes, vec![3, 2, 4]);
        assert_eq!(names, vec!["three", "two", "four"]);
        assert_eq!(custom, vec![Some("mine".to_string()), None, None]);
        assert_eq!(panes[active], 3);
    }

    #[test]
    fn shift_right_moves_the_pane_and_its_names_one_place() {
        let mut node = left_and_three_stack();
        assert_eq!(
            shift_in_stack(&mut node, 3, FocusDirection::Right),
            StackShift::Moved(4)
        );
        let (panes, names, custom, active) = stack_state(&node);
        assert_eq!(panes, vec![2, 4, 3]);
        assert_eq!(names, vec!["two", "four", "three"]);
        assert_eq!(custom, vec![None, None, Some("mine".to_string())]);
        assert_eq!(panes[active], 3);
    }

    #[test]
    fn shift_at_either_end_reports_the_edge_and_changes_nothing() {
        let mut node = left_and_three_stack();
        assert_eq!(
            shift_in_stack(&mut node, 3, FocusDirection::Left),
            StackShift::Moved(2)
        );
        let before = format!("{node:?}");
        assert_eq!(
            shift_in_stack(&mut node, 3, FocusDirection::Left),
            StackShift::AtEdge
        );
        assert_eq!(format!("{node:?}"), before);

        let mut node = left_and_three_stack();
        assert_eq!(
            shift_in_stack(&mut node, 3, FocusDirection::Right),
            StackShift::Moved(4)
        );
        let before = format!("{node:?}");
        assert_eq!(
            shift_in_stack(&mut node, 3, FocusDirection::Right),
            StackShift::AtEdge
        );
        assert_eq!(format!("{node:?}"), before);
    }

    #[test]
    fn shift_up_or_down_reports_the_edge_from_any_place_in_the_stack() {
        for pane in [2, 3, 4] {
            for dir in [FocusDirection::Up, FocusDirection::Down] {
                let mut node = left_and_three_stack();
                let before = format!("{node:?}");
                assert_eq!(
                    shift_in_stack(&mut node, pane, dir.clone()),
                    StackShift::AtEdge,
                    "pane {pane} {dir:?}"
                );
                assert_eq!(format!("{node:?}"), before, "pane {pane} {dir:?}");
            }
        }
    }

    #[test]
    fn shift_of_a_lone_or_missing_pane_changes_nothing() {
        let mut node = left_and_three_stack();
        let before = format!("{node:?}");
        for dir in [
            FocusDirection::Left,
            FocusDirection::Right,
            FocusDirection::Up,
            FocusDirection::Down,
        ] {
            assert_eq!(
                shift_in_stack(&mut node, 1, dir.clone()),
                StackShift::NotStacked
            );
            assert_eq!(
                shift_in_stack(&mut node, 99, dir.clone()),
                StackShift::NotStacked
            );
        }
        assert_eq!(format!("{node:?}"), before);
    }

    #[test]
    fn shift_pads_short_name_vectors_instead_of_panicking() {
        let mut node = LayoutNode::Stack {
            panes: vec![1, 2, 3],
            names: vec![],
            custom_names: vec![],
            active: 1,
        };
        assert_eq!(
            shift_in_stack(&mut node, 2, FocusDirection::Right),
            StackShift::Moved(3)
        );
        match node {
            LayoutNode::Stack {
                panes,
                names,
                custom_names,
                active,
            } => {
                assert_eq!(panes, vec![1, 3, 2]);
                assert_eq!(names.len(), 3);
                assert_eq!(custom_names.len(), 3);
                assert_eq!(active, 2);
            }
            other => panic!("expected Stack, got {other:?}"),
        }
    }
}

#[cfg(test)]
mod popup_geometry_tests {
    use super::*;

    fn area(width: u16, height: u16) -> Rect {
        Rect {
            x: 0,
            y: 0,
            width,
            height,
        }
    }

    #[test]
    fn popup_rect_default_80_pct_is_centered() {
        // 100x30 area, 80% -> 80x24, centered: x=(100-80)/2=10, y=(30-24)/2=3.
        let r = popup_rect(area(100, 30), (80, 80));
        assert_eq!(
            r,
            Rect {
                x: 10,
                y: 3,
                width: 80,
                height: 24
            }
        );
    }

    #[test]
    fn popup_rect_honors_area_origin_offset() {
        let r = popup_rect(
            Rect {
                x: 5,
                y: 7,
                width: 100,
                height: 30,
            },
            (80, 80),
        );
        assert_eq!(r.x, 5 + 10);
        assert_eq!(r.y, 7 + 3);
        assert_eq!((r.width, r.height), (80, 24));
    }

    #[test]
    fn popup_rect_odd_remainder_biases_up_and_left() {
        // 101x31 area, 80% -> 80x24; remainders 21 and 7 are odd -> 10 / 3.
        let r = popup_rect(area(101, 31), (80, 80));
        assert_eq!((r.x, r.width), (10, 80));
        assert_eq!((r.y, r.height), (3, 24));
        // Centered means the trailing gap is at most one cell larger.
        assert!((101 - r.width - r.x) - r.x <= 1);
        assert!((31 - r.height - r.y) - r.y <= 1);
    }

    #[test]
    fn popup_rect_100_pct_fills_the_area_exactly() {
        let r = popup_rect(area(100, 30), (100, 100));
        assert_eq!(r, area(100, 30));
    }

    #[test]
    fn popup_rect_clamps_percentages_out_of_range() {
        // 0% and 5% clamp up to POPUP_MIN_PCT (20); 200% clamps down to 100.
        assert_eq!(clamp_popup_size((0, 5)), (POPUP_MIN_PCT, POPUP_MIN_PCT));
        assert_eq!(clamp_popup_size((200, 101)), (POPUP_MAX_PCT, POPUP_MAX_PCT));
        let lo = popup_rect(area(100, 30), (0, 0));
        assert_eq!((lo.width, lo.height), (20, 6));
        let hi = popup_rect(area(100, 30), (255, 255));
        assert_eq!((hi.width, hi.height), (100, 30));
    }

    #[test]
    fn popup_rect_enforces_minimum_interior() {
        // 20% of 40 cols = 8 and 20% of 20 rows = 4: both below the
        // interior+frame minimums, so both are widened to 12 x 5.
        let r = popup_rect(area(40, 20), (20, 20));
        assert_eq!(r.width, POPUP_MIN_INTERIOR_COLS + 2);
        assert_eq!(r.height, POPUP_MIN_INTERIOR_ROWS + 2);
        // The interior is still usable after removing the 1-cell frame.
        assert!(r.width - 2 >= POPUP_MIN_INTERIOR_COLS);
        assert!(r.height - 2 >= POPUP_MIN_INTERIOR_ROWS);
    }

    #[test]
    fn popup_rect_never_overflows_a_tiny_area() {
        // Smaller than the minimum popup: fill the area rather than overflow.
        for (w, h) in [(1u16, 1u16), (4, 2), (11, 4), (12, 5), (0, 0)] {
            let a = area(w, h);
            let r = popup_rect(a, (80, 80));
            assert!(r.width <= a.width, "width {} > area {}", r.width, a.width);
            assert!(
                r.height <= a.height,
                "height {} > area {}",
                r.height,
                a.height
            );
            assert!(r.x + r.width <= a.x + a.width);
            assert!(r.y + r.height <= a.y + a.height);
        }
        assert_eq!(popup_rect(area(4, 2), (80, 80)), area(4, 2));
    }

    #[test]
    fn popup_rect_is_monotonic_in_percentage() {
        let mut prev = 0;
        for pct in [20u8, 30, 50, 80, 100] {
            let r = popup_rect(area(200, 60), (pct, pct));
            assert!(r.width >= prev, "width shrank at {pct}%");
            prev = r.width;
        }
        assert_eq!(popup_rect(area(200, 60), (50, 50)).width, 100);
    }
}

#[cfg(test)]
mod order_swap_tests {
    use super::*;

    const AREA: Rect = Rect {
        x: 0,
        y: 0,
        width: 120,
        height: 40,
    };

    const DIRECTIONS: [FocusDirection; 4] = [
        FocusDirection::Left,
        FocusDirection::Right,
        FocusDirection::Up,
        FocusDirection::Down,
    ];

    fn sorted_rects(node: &LayoutNode) -> Vec<(PaneId, Rect)> {
        let mut rects = compute_layout(node, AREA, 0);
        rects.sort_by_key(|&(pane, _)| pane);
        rects
    }

    #[test]
    fn every_automatic_layout_expresses_every_neighbor_swap_as_a_reorder() {
        let masters = [
            MasterPosition::Center,
            MasterPosition::Left,
            MasterPosition::Right,
        ]
        .map(|position| MasterLayout {
            master_pane: Some(3),
            ..MasterLayout::at(position)
        });
        let mut modes: Vec<LayoutMode> = LayoutMode::automatic_modes().to_vec();
        modes.extend(masters.into_iter().map(LayoutMode::Master));
        let mut swaps = 0;
        for mode in &modes {
            for count in 2..=6u64 {
                let order: Vec<PaneId> = (1..=count).collect();
                for &moved in &order {
                    let shown = mode.build_tree(&order, moved);
                    for dir in DIRECTIONS {
                        let Some(neighbor) = find_neighbor(&shown, AREA, moved, dir, 0) else {
                            continue;
                        };
                        let swap =
                            swap_in_build_order(mode, &order, moved, &shown, AREA, moved, neighbor)
                                .unwrap_or_else(|| {
                                    panic!(
                                        "{} with {count} panes: {moved} <-> {neighbor}",
                                        mode.name()
                                    )
                                });
                        let mut expected = shown.clone();
                        assert!(swap_panes(&mut expected, moved, neighbor));
                        assert_eq!(sorted_rects(&swap.tree), sorted_rects(&expected));
                        assert_eq!(swap.mode.name(), mode.name());
                        let mut reordered = order.clone();
                        reordered.swap(swap.i, swap.j);
                        assert_eq!(
                            sorted_rects(&swap.mode.build_tree(&reordered, moved)),
                            sorted_rects(&expected),
                            "the returned mode and order rebuild the swapped tree"
                        );
                        swaps += 1;
                    }
                }
            }
        }
        assert!(swaps > 100, "the sweep found neighbors ({swaps})");
    }

    #[test]
    fn a_swap_out_of_the_master_slot_moves_the_master_slot() {
        let mode = LayoutMode::Master(MasterLayout {
            master_pane: Some(2),
            ..MasterLayout::default()
        });
        let order = [1, 2, 3];
        let shown = mode.build_tree(&order, 2);
        let neighbor = find_neighbor(&shown, AREA, 2, FocusDirection::Left, 0).expect("left");
        let swap = swap_in_build_order(&mode, &order, 2, &shown, AREA, 2, neighbor).expect("swap");
        match swap.mode {
            LayoutMode::Master(m) => assert_eq!(m.master_pane, Some(neighbor)),
            other => panic!("expected master, got {}", other.name()),
        }
    }

    #[test]
    fn a_tree_that_drifted_from_its_order_is_not_reordered() {
        let mode = LayoutMode::Bsp(BspLayout);
        let order = [1, 2];
        let mut shown = mode.build_tree(&order, 1);
        if let LayoutNode::Split { ratio, .. } = &mut shown {
            *ratio = 0.3;
        }
        assert!(swap_in_build_order(&mode, &order, 1, &shown, AREA, 1, 2).is_none());
    }

    #[test]
    fn custom_is_never_reordered() {
        let mode = LayoutMode::Custom(CustomLayout);
        let order = [1, 2];
        let shown = mode.build_tree(&order, 1);
        assert!(swap_in_build_order(&mode, &order, 1, &shown, AREA, 1, 2).is_none());
    }
}

#[cfg(test)]
mod split_geometry_tests {
    use super::*;

    fn area(width: u16, height: u16) -> Rect {
        Rect {
            x: 0,
            y: 0,
            width,
            height,
        }
    }

    fn split(
        direction: Direction,
        ratio: f32,
        first: LayoutNode,
        second: LayoutNode,
    ) -> LayoutNode {
        LayoutNode::Split {
            direction,
            ratio,
            first: Box::new(first),
            second: Box::new(second),
        }
    }

    fn two_side_by_side() -> LayoutNode {
        split(
            Direction::Vertical,
            0.5,
            LayoutNode::new_stack(1),
            LayoutNode::new_stack(2),
        )
    }

    /// a | (b over c)
    fn nested() -> LayoutNode {
        split(
            Direction::Vertical,
            0.5,
            LayoutNode::new_stack(1),
            split(
                Direction::Horizontal,
                0.5,
                LayoutNode::new_stack(2),
                LayoutNode::new_stack(3),
            ),
        )
    }

    fn rect_of(rects: &[(PaneId, Rect)], id: PaneId) -> Rect {
        rects.iter().find(|(p, _)| *p == id).unwrap().1
    }

    #[test]
    fn split_rects_are_the_areas_the_children_were_given() {
        let mut stacked = nested();
        assert!(stacked.add_to_stack(3, 4));
        for gap in [0, 1] {
            for tree in [two_side_by_side(), nested(), stacked.clone()] {
                let rects = compute_layout(&tree, area(100, 29), gap);
                let splits = compute_splits(&tree, area(100, 29), gap);
                let root = &splits[0];
                assert!(root.path.is_empty());
                assert_eq!(root.area, area(100, 29));
                assert_eq!(root.first, rect_of(&rects, 1));
                if splits.len() == 1 {
                    assert_eq!(root.second, rect_of(&rects, 2));
                    continue;
                }
                let inner = &splits[1];
                assert_eq!(inner.path, vec![true]);
                assert_eq!(inner.area, root.second);
                assert_eq!(inner.first, rect_of(&rects, 2));
                let c = rects.iter().find(|(p, _)| *p == 3 || *p == 4).unwrap().1;
                assert_eq!(inner.second, c);
            }
        }
    }

    #[test]
    fn a_single_stack_has_no_split() {
        assert!(compute_splits(&LayoutNode::new_stack(1), area(100, 29), 0).is_empty());
    }

    #[test]
    fn the_band_is_the_inset_cells_either_side_of_the_boundary() {
        let tree = two_side_by_side();
        let splits = compute_splits(&tree, area(100, 29), 0);
        let boundary = splits[0].second.x;
        assert_eq!(boundary, 50);
        let tmux = (1, 0);
        assert!(split_at(&splits, tmux, boundary - 1, 5).is_some());
        assert!(split_at(&splits, tmux, boundary - 2, 5).is_none());
        assert!(split_at(&splits, tmux, boundary, 5).is_none());
        let zellij = (1, 1);
        assert!(split_at(&splits, zellij, boundary - 1, 5).is_some());
        assert!(split_at(&splits, zellij, boundary, 5).is_some());
        assert!(split_at(&splits, zellij, boundary - 2, 5).is_none());
        assert!(split_at(&splits, zellij, boundary + 1, 5).is_none());
        assert!(split_at(&splits, zellij, boundary, 29).is_none());

        let gapped = compute_splits(&tree, area(100, 29), 1);
        let end_first = gapped[0].first.x + gapped[0].first.width;
        assert_eq!(gapped[0].second.x, end_first + 1);
        for x in end_first - 1..=end_first + 1 {
            assert!(split_at(&gapped, zellij, x, 5).is_some(), "x={x}");
        }
        assert!(split_at(&gapped, zellij, end_first + 2, 5).is_none());
    }

    #[test]
    fn the_outer_split_wins_at_a_junction() {
        let tree = nested();
        let splits = compute_splits(&tree, area(100, 29), 0);
        let inner_row = splits[1].second.y;
        let outer_col = splits[0].second.x;
        let hit = split_at(&splits, (1, 1), outer_col, inner_row).unwrap();
        assert!(hit.path.is_empty());
        let hit = split_at(&splits, (1, 1), outer_col + 5, inner_row).unwrap();
        assert_eq!(hit.path, vec![true]);
        assert!(split_at(&splits, (1, 1), outer_col - 5, inner_row).is_none());
    }

    #[test]
    fn the_grab_offset_is_measured_from_the_boundary() {
        let splits = compute_splits(&two_side_by_side(), area(100, 29), 0);
        assert_eq!(grab_offset(&splits[0], 49, 3), -1);
        assert_eq!(grab_offset(&splits[0], 50, 3), 0);
        let gapped = compute_splits(&two_side_by_side(), area(100, 29), 1);
        let second = gapped[0].second.x;
        assert_eq!(grab_offset(&gapped[0], second, 3), 1);
    }

    #[test]
    fn the_ratio_puts_the_grabbed_cell_under_the_pointer() {
        for gap in [0u16, 1] {
            for extent in 10u16..=200 {
                let usable = extent - gap;
                for direction in [Direction::Vertical, Direction::Horizontal] {
                    let whole = match direction {
                        Direction::Vertical => area(extent, 7),
                        Direction::Horizontal => area(7, extent),
                    };
                    let geom = SplitGeom {
                        path: Vec::new(),
                        direction: direction.clone(),
                        area: whole,
                        first: whole,
                        second: whole,
                    };
                    for first_size in 0..=usable {
                        let wanted = f32::from(first_size) / f32::from(usable);
                        if !(MIN_RATIO..=MAX_RATIO).contains(&wanted)
                            || first_size < MIN_PANE_SIZE
                            || first_size > usable - MIN_PANE_SIZE
                        {
                            continue;
                        }
                        for grab in [-1i32, 0, 1] {
                            let p = (i32::from(first_size) + grab) as u16;
                            let (x, y) = match direction {
                                Direction::Vertical => (p, 3),
                                Direction::Horizontal => (3, p),
                            };
                            let ratio = ratio_for(&geom, gap, grab, x, y);
                            let (first, _) = split_rect(whole, &direction, ratio, gap);
                            let got = match direction {
                                Direction::Vertical => first.width,
                                Direction::Horizontal => first.height,
                            };
                            assert_eq!(
                                got, first_size,
                                "extent={extent} gap={gap} grab={grab} ratio={ratio}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn the_ratio_clamps_as_a_keyboard_resize_does() {
        let splits = compute_splits(&two_side_by_side(), area(100, 29), 0);
        assert_eq!(ratio_for(&splits[0], 0, -1, 0, 3), MIN_RATIO);
        assert_eq!(ratio_for(&splits[0], 0, -1, 99, 3), MAX_RATIO);
    }

    #[test]
    fn setting_a_ratio_changes_only_the_addressed_split() {
        let mut tree = nested();
        assert!(set_split_ratio(&mut tree, &[true], 0.3));
        assert_eq!(split_ratio(&tree, &[true]), Some(0.3));
        assert_eq!(split_ratio(&tree, &[]), Some(0.5));
        assert!(set_split_ratio(&mut tree, &[], 2.0));
        assert_eq!(split_ratio(&tree, &[]), Some(MAX_RATIO));
        assert!(!set_split_ratio(&mut tree, &[false], 0.3));
        assert!(!set_split_ratio(&mut tree, &[true, true, false], 0.3));
        assert_eq!(split_ratio(&tree, &[false]), None);
    }
}
