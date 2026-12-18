//! Client-side terminal chrome: sidebars around the server's content area.
//!
//! The server never learns sidebars exist. The client computes a content rect,
//! sends it as `Resize`, blits server frames at its origin, and paints the
//! panels around them.

pub mod frame;
pub mod geometry;

use std::time::Duration;

use anyhow::Result;

// `MIN_CONTENT_COLS`/`MIN_CONTENT_ROWS` are deliberately NOT re-exported: this
// is a binary crate, so a `pub use` nothing outside `geometry` imports trips
// `unused_imports` under `-D warnings`.
use geometry::{bar_hit, collapse_button, collapse_glyph, drag_handle, expand_glyph, strip_chip};
pub use geometry::{
    bar_rects, content_point, content_rect, effective_sizes, frame_for, inset_for, pane_area,
    panel_rects, past_the_server_bar, status_bar_rect, BarHit, DragHandle, PanelGeom, SidebarEdge,
    SidebarGeom, SidebarStyle,
};

use crate::client::renderer::Renderer;
use crate::client::sidebar::blank_grid;
use crate::client::sidebar::{make_plugin, PanelFocus, PluginEvent, PluginRequest, SidebarPlugin};
use crate::config::sidebar::SidebarConfig;
use crate::config::theme::CompositorTheme;
use crate::config::{BorderStyle, StatusBarPosition};
use crate::protocol::RenderCell;
use crate::server::layout::{FocusDirection, Rect};

/// Where a pointer position belongs, in the order the client routes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PointerTarget {
    /// Not on any sidebar: the server's content.
    Content,
    /// Inside a laid-out panel.
    Panel { sidebar: usize, panel: usize },
    /// A cell of an expanded sidebar's collapse chip. Wins over the panel the
    /// chip is drawn inside.
    Button(usize),
    /// A cell of a collapsed sidebar's strip.
    Strip(usize),
    /// The rest of a sidebar: its frame or divider. Belongs to no panel.
    Frame(usize),
}

/// One plugin panel plus its layout weight.
pub struct Panel {
    pub plugin: Box<dyn SidebarPlugin>,
    pub weight: u16,
}

/// One sidebar docked to an edge.
pub struct Sidebar {
    pub edge: SidebarEdge,
    pub size: u16,
    pub visible: bool,
    pub style: SidebarStyle,
    /// Whether hiding leaves a one-cell strip. See [`SidebarGeom::is_strip`].
    pub collapse_to_strip: bool,
    pub panels: Vec<Panel>,
    /// Which panel takes keys when this sidebar is focused. Written by the
    /// navigation task (Task 7); tracked here from the start so focus survives
    /// leaving and re-entering a sidebar.
    pub focused_panel: usize,
}

/// Where keyboard focus currently lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChromeFocus {
    Content,
    Sidebar { sidebar: usize, panel: usize },
}

pub struct Chrome {
    pub sidebars: Vec<Sidebar>,
    pub focus: ChromeFocus,
    /// The border style the sidebars are framed in -- the SAME value the panes
    /// beside them are currently drawn with, so `ToggleStyle` reframes both in
    /// one keystroke.
    ///
    /// Held here rather than passed in because the style is not only a painting
    /// concern: the frame is drawn inside the bar, so `panel_rects` returns
    /// interiors, and every consumer of those -- mouse hit-testing, directional
    /// focus, the no-vanish resize check -- would otherwise have to thread it
    /// too. The client's live value lives in `run_client_loop`'s
    /// `view_border_style`; [`Chrome::set_border_style`] is what keeps the two
    /// in step, called at each site that flips it.
    pub border_style: BorderStyle,
}

impl Chrome {
    /// Build from config. An unknown plugin name logs a warning and is skipped
    /// so a config written for a later phase still loads; a sidebar left with
    /// no panels is dropped.
    ///
    /// **At most one sidebar per edge.** A second entry on an edge already
    /// claimed is warned about and dropped. `panel_rects` would happily stack
    /// them, but nothing else can address the inner one: `sidebar_on`,
    /// `toggle_edge` and `focus_edge` all resolve an edge to its FIRST match, so
    /// `SidebarToggleLeft` could never reach it and `Alt+h` would jump straight
    /// over it into the outer one. Silently accepting config that produces an
    /// unreachable sidebar is worse than refusing it.
    pub fn from_config(cfg: &[SidebarConfig]) -> Self {
        let mut sidebars: Vec<Sidebar> = Vec::new();
        for sc in cfg {
            if sidebars.iter().any(|s: &Sidebar| s.edge == sc.edge) {
                log::warn!(
                    "sidebar: a sidebar is already configured on the {:?} edge; \
                     dropping the extra one (only one sidebar per edge is addressable)",
                    sc.edge
                );
                continue;
            }
            let mut panels = Vec::new();
            for pc in &sc.panel {
                match make_plugin(pc) {
                    Some(plugin) => panels.push(Panel {
                        plugin,
                        weight: pc.weight.max(1),
                    }),
                    None => log::warn!(
                        "sidebar: unknown plugin {:?}; skipping this panel",
                        pc.plugin
                    ),
                }
            }
            if panels.is_empty() {
                log::warn!("sidebar: {:?} edge has no usable panels; dropping", sc.edge);
                continue;
            }
            sidebars.push(Sidebar {
                edge: sc.edge,
                size: sc.size,
                visible: sc.visible,
                style: sc.style,
                collapse_to_strip: sc.collapse_to_strip,
                panels,
                focused_panel: 0,
            });
        }
        Self {
            sidebars,
            focus: ChromeFocus::Content,
            // `AppearanceConfig`'s own default. The real value arrives via
            // `set_border_style` from the client's live style, which is what
            // `ToggleStyle` flips; this is only what a `Chrome` built outside
            // the client loop (the unit tests) frames with.
            border_style: BorderStyle::ZellijStyle,
        }
    }

    /// Adopt the border style the panes are being drawn with.
    ///
    /// Called wherever the client flips its live style (`ToggleStyle`, and on a
    /// config reload that rebuilds the chrome), so the sidebar frame never
    /// disagrees with the pane borders it sits against.
    pub fn set_border_style(&mut self, style: BorderStyle) {
        self.border_style = style;
    }

    /// Geometry descriptors for the pure layout functions.
    fn geoms(&self) -> Vec<SidebarGeom> {
        self.sidebars
            .iter()
            .map(|s| SidebarGeom {
                edge: s.edge,
                size: s.size,
                visible: s.visible,
                style: s.style,
                collapse_to_strip: s.collapse_to_strip,
                panels: s
                    .panels
                    .iter()
                    .map(|p| {
                        let (min_cols, min_rows) = p.plugin.min_size();
                        PanelGeom {
                            weight: p.weight,
                            min_cols,
                            min_rows,
                        }
                    })
                    .collect(),
            })
            .collect()
    }

    /// The rect handed to the server as `Resize`.
    pub fn content_rect(&self, term_cols: u16, term_rows: u16) -> Rect {
        content_rect(&self.geoms(), term_cols, term_rows)
    }

    /// The content rect minus the status-bar row -- the rect directional edge
    /// tests run against.
    ///
    /// The row dropped is always the LAST one: the server composites the status
    /// bar there unconditionally and never reads `status_bar_position`. See
    /// [`geometry::pane_area`] for why the argument is threaded anyway.
    pub fn pane_area(
        &self,
        term_cols: u16,
        term_rows: u16,
        status_bar: &StatusBarPosition,
    ) -> Rect {
        pane_area(self.content_rect(term_cols, term_rows), status_bar)
    }

    /// Absolute screen rects for every visible panel -- INTERIORS, inside the
    /// frame. See [`geometry::panel_rects`].
    pub fn panel_rects(&self, term_cols: u16, term_rows: u16) -> Vec<(usize, usize, Rect)> {
        panel_rects(&self.geoms(), term_cols, term_rows, &self.border_style)
    }

    /// Absolute screen rects for every visible sidebar's full extent, frame
    /// included.
    pub fn bar_rects(&self, term_cols: u16, term_rows: u16) -> Vec<(usize, Rect)> {
        bar_rects(&self.geoms(), term_cols, term_rows)
    }

    /// Which sidebar, if any, a screen coordinate falls inside -- counting the
    /// frame, which belongs to no panel.
    ///
    /// The frame is what makes this different from a `panel_rects` hit test: a
    /// click on a sidebar's border is inside the sidebar and inside no panel,
    /// and must be swallowed rather than translated into the content rect and
    /// forwarded to the server as a click on a pane.
    pub fn sidebar_at(&self, term_cols: u16, term_rows: u16, x: u16, y: u16) -> Option<usize> {
        self.bar_rects(term_cols, term_rows)
            .into_iter()
            .find(|(_, r)| x >= r.x && x < r.x + r.width && y >= r.y && y < r.y + r.height)
            .map(|(i, _)| i)
    }

    /// What the sidebar bar under a screen point is: an expanded sidebar's
    /// collapse button or the rest of its frame, or a collapsed sidebar's strip.
    pub fn bar_hit(
        &self,
        term_cols: u16,
        term_rows: u16,
        x: u16,
        y: u16,
    ) -> Option<(usize, BarHit)> {
        bar_hit(
            &self.geoms(),
            term_cols,
            term_rows,
            &self.border_style,
            x,
            y,
        )
    }

    /// Where the pointer at `(x, y)` goes.
    ///
    /// The collapse chip is asked first. It is drawn over cells inside a
    /// panel's rect, so a panel-first lookup would hand the click to the panel
    /// and the chip would never collapse anything. A chip or strip cell is never
    /// a panel's.
    pub fn pointer_target(&self, term_cols: u16, term_rows: u16, x: u16, y: u16) -> PointerTarget {
        match self.bar_hit(term_cols, term_rows, x, y) {
            Some((i, BarHit::Button)) => return PointerTarget::Button(i),
            Some((i, BarHit::Strip)) => return PointerTarget::Strip(i),
            _ => {}
        }
        let in_rect = |r: &Rect| x >= r.x && x < r.x + r.width && y >= r.y && y < r.y + r.height;
        if let Some((sidebar, panel, _)) = self
            .panel_rects(term_cols, term_rows)
            .into_iter()
            .find(|(_, _, r)| in_rect(r))
        {
            return PointerTarget::Panel { sidebar, panel };
        }
        match self.sidebar_at(term_cols, term_rows, x, y) {
            Some(i) => PointerTarget::Frame(i),
            None => PointerTarget::Content,
        }
    }

    /// The edge a left press at `(x, y)` collapses or expands: the sidebar whose
    /// chip or strip is there, and nothing for any other position.
    ///
    /// Position only, so the client can ask it before it asks anything else
    /// about a mouse event, whatever owns the screen (a live view included).
    pub fn collapse_press(
        &self,
        term_cols: u16,
        term_rows: u16,
        x: u16,
        y: u16,
    ) -> Option<SidebarEdge> {
        match self.pointer_target(term_cols, term_rows, x, y) {
            PointerTarget::Button(i) | PointerTarget::Strip(i) => Some(self.sidebars[i].edge),
            _ => None,
        }
    }

    /// The row the client draws the status bar on, or `None` while the
    /// server's own bar is shown. See [`geometry::status_bar_owned`].
    pub fn status_bar_rect(&self, term_cols: u16, term_rows: u16) -> Option<Rect> {
        status_bar_rect(&self.geoms(), term_cols, term_rows)
    }

    /// Paint the status bar across the terminal's last row, when the client
    /// owns it.
    ///
    /// `build` lays the row out for a given width and is only called when there
    /// is a row to paint. Nothing is emitted when the front buffer already
    /// holds that row: this runs after every server frame, and the bar changes
    /// far less often than the panes do.
    pub fn paint_status_bar(
        &self,
        renderer: &mut Renderer,
        term_cols: u16,
        term_rows: u16,
        build: impl FnOnce(u16) -> Vec<RenderCell>,
    ) -> Result<()> {
        let Some(rect) = self.status_bar_rect(term_cols, term_rows) else {
            return Ok(());
        };
        let mut row = build(rect.width);
        row.resize(rect.width as usize, RenderCell::default());
        if renderer.front_buffer().get(rect.y as usize) == Some(&row) {
            return Ok(());
        }
        renderer.paint_panel(rect, &[row])
    }

    /// Whether any sidebar currently occupies space.
    pub fn has_any_visible(&self, term_cols: u16, term_rows: u16) -> bool {
        effective_sizes(&self.geoms(), term_cols, term_rows)
            .iter()
            .any(|s| *s > 0)
    }

    /// Render every visible sidebar -- its frame and the panels inside it --
    /// into the renderer's front buffer.
    ///
    /// A framed sidebar is composed into ONE bar-sized grid and painted in a
    /// single `paint_panel`: the frame ring and the rules between panels are
    /// drawn first, then each plugin's grid is blitted at its interior offset.
    /// Painting the frame and the panels separately would write the interior
    /// twice per repaint, and would leave the frame's rows to be reconstructed
    /// from panel rects at every call site that needs them.
    ///
    /// A bar too small for a frame takes the pre-frame path unchanged -- one
    /// `paint_panel` per panel, nothing else touched -- so the degradation is
    /// literally the old rendering rather than an approximation of it.
    /// `focused_pane_rect` is the rect the server last reported for its focused
    /// pane, and it is here for [`Chrome::sync_focused_pane_border`]: a paint is
    /// where the screen is made to agree with `self.focus`, and un-highlighting
    /// the pane is half of that agreement. Pass `None` whenever the content rect
    /// is not showing that server frame -- a live View composites its own cells,
    /// so the rect describes a pane that is no longer on screen.
    pub fn paint(
        &self,
        renderer: &mut Renderer,
        term_cols: u16,
        term_rows: u16,
        theme: &CompositorTheme,
        focused_pane_rect: Option<&crate::protocol::PaneRect>,
    ) -> Result<()> {
        let rects = self.panel_rects(term_cols, term_rows);
        for (si, bar) in self.bar_rects(term_cols, term_rows) {
            if !self.sidebars[si].visible {
                let sb = &self.sidebars[si];
                let chip = strip_chip(sb.edge, bar).map(|c| {
                    let local = Rect {
                        x: c.x - bar.x,
                        y: c.y - bar.y,
                        ..c
                    };
                    (local, expand_glyph(sb.edge))
                });
                let mut grid = blank_grid(bar.width, bar.height, theme.border_bg());
                frame::draw_strip(&mut grid, chip, theme);
                renderer.paint_panel(bar, &grid)?;
                continue;
            }
            let mine: Vec<Rect> = rects
                .iter()
                .filter(|(s, _, _)| *s == si)
                .map(|(_, _, r)| *r)
                .collect();
            let panels: Vec<usize> = rects
                .iter()
                .filter(|(s, _, _)| *s == si)
                .map(|(_, p, _)| *p)
                .collect();
            if mine.is_empty() {
                // Every panel was dropped for being below its minimum. Painting
                // an empty frame would advertise a sidebar with nothing in it;
                // this is what the pre-frame code did too (it painted nothing).
                continue;
            }
            let f = frame_for(
                self.sidebars[si].style,
                &self.border_style,
                self.sidebars[si].edge,
                bar,
            );
            let render_panel = |pi: usize, r: Rect| {
                self.sidebars[si].panels[pi].plugin.render(
                    r.width,
                    r.height,
                    self.panel_focus(si, pi),
                    theme,
                )
            };

            if !f.framed {
                for (pi, r) in panels.iter().copied().zip(mine.iter().copied()) {
                    renderer.paint_panel(r, &render_panel(pi, r))?;
                }
                continue;
            }

            let mut grid = blank_grid(bar.width, bar.height, theme.border_bg());
            // The rule between two panels sits in the gap `split_panels` left:
            // immediately after the earlier panel ends, in bar-local
            // coordinates along the stack axis.
            let vertical = !matches!(self.sidebars[si].edge, SidebarEdge::Bottom);
            let rules: Vec<u16> = mine
                .windows(2)
                .map(|w| {
                    if vertical {
                        (w[0].y + w[0].height).saturating_sub(bar.y)
                    } else {
                        (w[0].x + w[0].width).saturating_sub(bar.x)
                    }
                })
                .collect();
            let active =
                matches!(self.focus, ChromeFocus::Sidebar { sidebar, .. } if sidebar == si);
            match self.sidebars[si].style {
                SidebarStyle::Boxed => frame::draw_sidebar_frame(
                    &mut grid,
                    &self.border_style,
                    self.sidebars[si].edge,
                    active,
                    &rules,
                    theme,
                ),
                SidebarStyle::Flat => {
                    frame::draw_flat_frame(&mut grid, self.sidebars[si].edge, &rules, theme)
                }
            }
            for (pi, r) in panels.iter().copied().zip(mine.iter().copied()) {
                let cells = render_panel(pi, r);
                let ox = r.x.saturating_sub(bar.x) as usize;
                let oy = r.y.saturating_sub(bar.y) as usize;
                for (dy, row) in cells.iter().enumerate() {
                    let Some(dest) = grid.get_mut(oy + dy) else {
                        break;
                    };
                    for (dx, cell) in row.iter().enumerate() {
                        let Some(slot) = dest.get_mut(ox + dx) else {
                            break;
                        };
                        *slot = cell.clone();
                    }
                }
            }
            let sb = &self.sidebars[si];
            if let Some(b) = collapse_button(sb.style, &self.border_style, sb.edge, bar) {
                let local = Rect {
                    x: b.x - bar.x,
                    y: b.y - bar.y,
                    ..b
                };
                let on_active_bar = panels.iter().zip(mine.iter()).any(|(&pi, r)| {
                    self.panel_focus(si, pi).header_lit()
                        && r.y == b.y
                        && (r.x..r.x + r.width).contains(&b.x)
                });
                frame::draw_chip(
                    &mut grid,
                    local,
                    collapse_glyph(sb.edge),
                    on_active_bar,
                    theme,
                );
            }
            renderer.paint_panel(bar, &grid)?;
        }
        self.sync_focused_pane_border(renderer, focused_pane_rect, theme)
    }

    /// The panel the sidebar returns to keeps a lit header while the keyboard
    /// is elsewhere, so the user can see where re-entering will land.
    fn panel_focus(&self, sidebar: usize, panel: usize) -> PanelFocus {
        match self.focus {
            ChromeFocus::Sidebar {
                sidebar: s,
                panel: p,
            } if s == sidebar => {
                if p == panel {
                    PanelFocus::Keyboard
                } else {
                    PanelFocus::Inactive
                }
            }
            _ if self.sidebars[sidebar].focused_panel == panel => PanelFocus::Remembered,
            _ => PanelFocus::Inactive,
        }
    }

    /// Re-colour the focused pane's border so that exactly one thing on screen
    /// reads as focused.
    ///
    /// The server has never heard of sidebars: it draws the session's focused
    /// pane with an active border unconditionally, and the client lights the
    /// focused sidebar's frame on top of that, so both rings claim the keyboard
    /// at once. The decision cannot move to the server -- `broadcast_full_render`
    /// composites ONE frame per session, so one client focusing its sidebar
    /// would dim the panes for every other client attached to it.
    ///
    /// Only the COLOUR changes, and it changes through
    /// [`border_fg`](crate::server::compositor::border_fg) -- the same rule
    /// `draw_zellij_panes` and `draw_sidebar_frame` ask -- so there is still one
    /// statement of active-vs-inactive and no second border painter here.
    ///
    /// Three things bound what is touched, and each one is load-bearing:
    ///
    /// * **zellij style only.** `draw_tmux_panes` takes the focused pane id as
    ///   `_focused_pane` and never reads it, and every divider is asked for with
    ///   `false` (`draw_tmux_dividers`), so under tmux nothing tracks pane focus
    ///   and there is nothing to undo.
    /// * **box glyphs only.** They are the only cells on a zellij border whose
    ///   colour tracks focus: `build_top_border_content` overlays the top edge
    ///   with labels in `label_colors`, stack tabs in `tab_inactive_fg` /
    ///   `mode_colors`, and -- decisively -- the `" | "` tab separator in
    ///   `theme.frame_fg`, the INACTIVE colour, on an ACTIVE pane's border.
    ///   Swapping colours across the whole ring would promote those separators
    ///   to the active colour on every repaint.
    /// * **the box's own corners must be there.** A pane below
    ///   `fits_zellij_border` has no border at all, and the ring computed for it
    ///   is its neighbours' borders; without this check the restore direction
    ///   would light those up.
    fn sync_focused_pane_border(
        &self,
        renderer: &mut Renderer,
        focused_pane_rect: Option<&crate::protocol::PaneRect>,
        theme: &CompositorTheme,
    ) -> Result<()> {
        use crate::server::compositor::{
            border_fg, BOX_BOTTOM_LEFT, BOX_BOTTOM_RIGHT, BOX_HORIZONTAL, BOX_TOP_LEFT,
            BOX_TOP_RIGHT, BOX_VERTICAL,
        };

        if !matches!(self.border_style, BorderStyle::ZellijStyle) {
            return Ok(());
        }
        // While the popup layer is up, `focused_pane_rect` is the popup's
        // interior, and the box's frame is drawn by the client already in the
        // focused colour. The front buffer never holds that frame, only what is
        // under the box, so the ring check below can only ever match a stale
        // pane border hidden by the box.
        if renderer.popup_rect().is_some() {
            return Ok(());
        }
        let Some(pane) = focused_pane_rect else {
            return Ok(());
        };
        // The server reports the pane's INTERIOR (see `BORDER_INSET`), so the
        // border ring is that rect grown by one cell on each side. A rect
        // already at row/column 0 has no room for a ring and cannot be a
        // bordered pane's interior.
        let (Some(rx), Some(ry)) = (
            pane.x.checked_sub(BORDER_INSET),
            pane.y.checked_sub(BORDER_INSET),
        ) else {
            return Ok(());
        };
        let w = pane.width as usize + 2 * BORDER_INSET as usize;
        let h = pane.height as usize + 2 * BORDER_INSET as usize;

        // Server frames are blitted at the content origin, so the reported rect
        // is content-relative and the ring must be moved by it.
        let (ox, oy) = renderer.origin();
        let (ax, ay) = (ox as usize + rx as usize, oy as usize + ry as usize);

        // Clipped to the content rect, not the terminal: a ring that ran past it
        // would recolour a sidebar's columns. A real border ring is always
        // wholly inside -- the server drew it there -- so anything that is not
        // is a rect that does not describe what is on screen, and is skipped
        // rather than trimmed.
        let (cc, cr) = renderer.content_size();
        let (right, bottom) = (ox as usize + cc as usize, oy as usize + cr as usize);
        let (tc, tr) = renderer.size();
        if ax + w > right.min(tc as usize) || ay + h > bottom.min(tr as usize) {
            return Ok(());
        }

        let front = renderer.front_buffer();
        if front[ay][ax].c != BOX_TOP_LEFT
            || front[ay][ax + w - 1].c != BOX_TOP_RIGHT
            || front[ay + h - 1][ax].c != BOX_BOTTOM_LEFT
            || front[ay + h - 1][ax + w - 1].c != BOX_BOTTOM_RIGHT
        {
            return Ok(());
        }

        // A sidebar holding the keyboard means the pane does not: swap the
        // border to the colour the OTHER side of that answer produces.
        let sidebar_focused = matches!(self.focus, ChromeFocus::Sidebar { .. });
        let from = border_fg(theme, sidebar_focused);
        let to = border_fg(theme, !sidebar_focused);
        if from == to {
            return Ok(());
        }

        let is_box = |c: char| {
            matches!(
                c,
                BOX_TOP_LEFT
                    | BOX_TOP_RIGHT
                    | BOX_BOTTOM_LEFT
                    | BOX_BOTTOM_RIGHT
                    | BOX_HORIZONTAL
                    | BOX_VERTICAL
            )
        };

        // The ring as four one-cell strips, so the pane's contents are never
        // re-emitted. Built from the front buffer and handed back to
        // `paint_panel`, which is what stores AND emits every other client-side
        // cell -- the recolour cannot drift from how it is drawn.
        let mut strips: Vec<(Rect, Vec<Vec<RenderCell>>)> = Vec::new();
        let row_strip = |y: usize| {
            let cells: Vec<RenderCell> = front[y][ax..ax + w].to_vec();
            (
                Rect {
                    x: ax as u16,
                    y: y as u16,
                    width: w as u16,
                    height: 1,
                },
                vec![cells],
            )
        };
        strips.push(row_strip(ay));
        strips.push(row_strip(ay + h - 1));
        for x in [ax, ax + w - 1] {
            let cells: Vec<Vec<RenderCell>> = (ay + 1..ay + h - 1)
                .map(|y| vec![front[y][x].clone()])
                .collect();
            strips.push((
                Rect {
                    x: x as u16,
                    y: (ay + 1) as u16,
                    width: 1,
                    height: (h - 2) as u16,
                },
                cells,
            ));
        }

        let mut any = false;
        for (_, grid) in strips.iter_mut() {
            for row in grid.iter_mut() {
                for cell in row.iter_mut() {
                    if is_box(cell.c) && cell.fg == from {
                        cell.fg = to.clone();
                        any = true;
                    }
                }
            }
        }
        // The steady state -- every frame while focus has not moved -- finds the
        // ring already in the right colour. Emitting nothing then keeps this off
        // the render hot path.
        if !any {
            return Ok(());
        }
        for (rect, grid) in strips {
            renderer.paint_panel(rect, &grid)?;
        }
        Ok(())
    }

    /// Lay the panels out, tell each one the size it got, and collect whatever
    /// they need the client to do.
    ///
    /// Returned as `(sidebar, panel, request)` so the client can name the
    /// requester in a log line. It used to be the ADDRESS a panel-targeted
    /// answer came back to -- `Chrome::deliver`, the counterpart to this
    /// function -- but every panel-targeted event belonged to the aux pane
    /// behind the old `files` plugin, and both went with it. What is left is
    /// broadcast, claimed by the panel it belongs to (`DirectoryListing`
    /// correlates on `(conn, path)`).
    ///
    /// `on_size` reaches only the panels the chrome actually placed, which is
    /// what makes a hidden panel free; `take_requests` reaches ALL of them, so
    /// a request a panel was holding when a resize hid it is not stranded.
    pub fn pump(&mut self, term_cols: u16, term_rows: u16) -> Vec<(usize, usize, PluginRequest)> {
        for (si, pi, r) in self.panel_rects(term_cols, term_rows) {
            let plugin = &mut self.sidebars[si].panels[pi].plugin;
            plugin.on_size(r.width, r.height);
            // Only PLACED panels are ticked, which is the same rule `on_size`
            // follows and the reason a hidden sidebar costs nothing. A panel is
            // ticked whenever any panel's timer fires, so it checks its own
            // deadline; see `SidebarPlugin::tick`.
            plugin.tick();
        }
        let mut out = Vec::new();
        for (si, s) in self.sidebars.iter_mut().enumerate() {
            for (pi, p) in s.panels.iter_mut().enumerate() {
                out.extend(
                    p.plugin
                        .take_requests()
                        .into_iter()
                        .map(|req| (si, pi, req)),
                );
            }
        }
        out
    }

    /// Whether some panel must be painted again. See
    /// [`crate::client::sidebar::SidebarPlugin::take_redraw`].
    pub fn take_redraw(&mut self) -> bool {
        self.sidebars
            .iter_mut()
            .flat_map(|s| s.panels.iter_mut())
            .fold(false, |any, p| p.plugin.take_redraw() | any)
    }

    /// Broadcast a pushed event to every plugin. Consumed by the session-tree
    /// tasks (Tasks 10 and 12).
    pub fn broadcast(&mut self, ev: &PluginEvent) {
        for s in &mut self.sidebars {
            for p in &mut s.panels {
                p.plugin.on_event(ev);
            }
        }
    }

    /// How long until some PLACED panel wants ticking, or `None` if none does.
    ///
    /// The soonest across the panels this size actually places, so the client
    /// arms one timer for all of them -- and none at all when every panel is
    /// hidden or event-driven. Deliberately NOT the `wants_*` treatment, which
    /// ignores visibility: a standing subscription costs nothing between pushes,
    /// whereas a timer wakes the event loop on a schedule whether or not anyone
    /// can see the result.
    pub fn next_poll(&self, term_cols: u16, term_rows: u16) -> Option<Duration> {
        self.panel_rects(term_cols, term_rows)
            .into_iter()
            .filter_map(|(si, pi, _)| self.sidebars[si].panels[pi].plugin.poll_after())
            .min()
    }

    /// Whether any configured panel wants the session-tree push.
    ///
    /// Deliberately NOT gated on visibility. A panel that is hidden -- by the
    /// user, or by `effective_sizes` force-hiding a sidebar the terminal is too
    /// small for -- must still be current the instant it comes back, and a
    /// visibility-gated subscription would subscribe and unsubscribe on every
    /// resize that crosses that threshold. The push only fires on structural
    /// change, so the standing subscription costs nothing between them.
    pub fn wants_session_tree(&self) -> bool {
        self.sidebars
            .iter()
            .any(|s| s.panels.iter().any(|p| p.plugin.wants_session_tree()))
    }

    /// Whether any configured panel wants the server's agent push. The same
    /// reconcile as the tree's, on its own flag: the two subscriptions are
    /// independent and a client may want either alone.
    pub fn wants_agents(&self) -> bool {
        self.sidebars
            .iter()
            .any(|s| s.panels.iter().any(|p| p.plugin.wants_agents()))
    }

    /// Whether any configured panel lists the views. See
    /// [`crate::client::sidebar::SidebarPlugin::wants_views`].
    pub fn wants_views(&self) -> bool {
        self.sidebars
            .iter()
            .any(|s| s.panels.iter().any(|p| p.plugin.wants_views()))
    }

    /// Whether any configured panel shows the plan limits.
    pub fn wants_quota(&self) -> bool {
        self.sidebars
            .iter()
            .any(|s| s.panels.iter().any(|p| p.plugin.wants_quota()))
    }

    /// Whether a panel that shows the plan limits is on screen at this size.
    /// Unlike the `wants_*` questions, visibility counts: a subscription makes
    /// the server run the agents' CLIs, and nobody sees a hidden panel.
    pub fn quota_placed(&self, term_cols: u16, term_rows: u16) -> bool {
        self.panel_rects(term_cols, term_rows)
            .into_iter()
            .any(|(si, pi, _)| self.sidebars[si].panels[pi].plugin.wants_quota())
    }

    /// Index of the first visible sidebar on `edge`, if any. Consumed by the
    /// navigation task (Task 7).
    pub fn sidebar_on(&self, edge: SidebarEdge, term_cols: u16, term_rows: u16) -> Option<usize> {
        let sizes = effective_sizes(&self.geoms(), term_cols, term_rows);
        self.sidebars
            .iter()
            .enumerate()
            .find(|(i, s)| s.edge == edge && s.visible && sizes[*i] > 0)
            .map(|(i, _)| i)
    }
}

impl Chrome {
    /// Toggle a sidebar's visibility. Returns `true` if anything changed.
    ///
    /// Hiding the sidebar that currently holds focus returns focus to the
    /// content -- otherwise the keyboard would be trapped in a panel that is
    /// no longer on screen.
    pub fn toggle_edge(&mut self, edge: SidebarEdge) -> bool {
        let Some(i) = self.sidebars.iter().position(|s| s.edge == edge) else {
            return false;
        };
        self.sidebars[i].visible = !self.sidebars[i].visible;
        if !self.sidebars[i].visible {
            if let ChromeFocus::Sidebar { sidebar, panel } = self.focus {
                if sidebar == i {
                    self.sidebars[i].focused_panel = panel;
                    self.focus = ChromeFocus::Content;
                }
            }
        }
        true
    }

    /// Focus a sidebar, opening it first if hidden. Returns `false` when there
    /// is no such sidebar, or when it cannot be laid out at this terminal size.
    ///
    /// The size check is not cosmetic: `effective_sizes` force-hides a sidebar
    /// that would leave too little content, and a panel dropped for being below
    /// its `min_size` is not painted either. Focusing one of those would swallow
    /// every keystroke into a panel nobody can see.
    pub fn focus_edge(&mut self, edge: SidebarEdge, term_cols: u16, term_rows: u16) -> bool {
        let Some(i) = self.sidebars.iter().position(|s| s.edge == edge) else {
            log::debug!("sidebar: focus_edge({edge:?}) -- no sidebar on that edge");
            return false;
        };
        let was_visible = self.sidebars[i].visible;
        self.sidebars[i].visible = true;
        let rects = self.panel_rects(term_cols, term_rows);
        let mut mine = rects.iter().filter(|(s, _, _)| *s == i).map(|(_, p, _)| *p);
        let Some(first) = mine.next() else {
            // Logged rather than silent: to the user this looks like a dropped
            // keypress, and `client.log` is where that gets diagnosed.
            log::debug!(
                "sidebar: focus_edge({edge:?}) refused -- no panel is laid out at {term_cols}x{term_rows}; leaving focus on the content"
            );
            self.sidebars[i].visible = was_visible;
            return false;
        };
        // Return to the panel the user last left, when it is still laid out.
        let want = self.sidebars[i].focused_panel;
        let panel = if rects.iter().any(|(s, p, _)| *s == i && *p == want) {
            want
        } else {
            first
        };
        self.focus = ChromeFocus::Sidebar { sidebar: i, panel };
        self.sidebars[i].focused_panel = panel;
        true
    }

    /// Put focus back on `edge`'s panel `panel` after a rebuild, without
    /// opening anything.
    ///
    /// The difference from [`Chrome::focus_edge`] is the missing
    /// `visible = true`: this restores focus the user already had, so a
    /// sidebar the new config hides must stay hidden. Everything else is the
    /// same, and for the same reason -- the target is checked against
    /// `panel_rects`, not against `panels.len()`, because `split_panels` drops
    /// a panel whose weighted share falls below its `min_size`. A surviving
    /// edge whose stack changed shape can leave `panel` naming something that
    /// is never painted, and focusing that swallows every keystroke into a
    /// panel nobody can see.
    ///
    /// Falls back to the sidebar's first laid-out panel, and returns `false`
    /// (leaving focus alone) when the edge is gone or none of its panels are
    /// laid out.
    pub fn refocus_edge(
        &mut self,
        edge: SidebarEdge,
        panel: usize,
        term_cols: u16,
        term_rows: u16,
    ) -> bool {
        let Some(i) = self.sidebars.iter().position(|s| s.edge == edge) else {
            return false;
        };
        let rects = self.panel_rects(term_cols, term_rows);
        let mut mine = rects.iter().filter(|(s, _, _)| *s == i).map(|(_, p, _)| *p);
        let Some(first) = mine.next() else {
            return false;
        };
        let panel = if rects.iter().any(|(s, p, _)| *s == i && *p == panel) {
            panel
        } else {
            first
        };
        self.focus = ChromeFocus::Sidebar { sidebar: i, panel };
        self.sidebars[i].focused_panel = panel;
        true
    }

    /// Cycle focus through every visible panel, then back to the content area.
    pub fn cycle_focus(&mut self, term_cols: u16, term_rows: u16) {
        let rects = self.panel_rects(term_cols, term_rows);
        if rects.is_empty() {
            self.focus = ChromeFocus::Content;
            return;
        }
        self.focus = match self.focus {
            ChromeFocus::Content => {
                let (s, p, _) = rects[0];
                ChromeFocus::Sidebar {
                    sidebar: s,
                    panel: p,
                }
            }
            ChromeFocus::Sidebar { sidebar, panel } => {
                let at = rects
                    .iter()
                    .position(|(s, p, _)| *s == sidebar && *p == panel);
                match at {
                    Some(i) if i + 1 < rects.len() => {
                        let (s, p, _) = rects[i + 1];
                        ChromeFocus::Sidebar {
                            sidebar: s,
                            panel: p,
                        }
                    }
                    _ => ChromeFocus::Content,
                }
            }
        };
        if let ChromeFocus::Sidebar { sidebar, panel } = self.focus {
            self.sidebars[sidebar].focused_panel = panel;
        }
    }

    /// The focused panel's `(sidebar, panel)` indices, but only while that
    /// panel is actually laid out.
    ///
    /// Focus is plain indices, so a resize that force-hides a sidebar or drops
    /// an undersized panel can leave it pointing at something not on screen.
    /// Every keyboard path goes through this rather than indexing `sidebars`
    /// directly.
    pub fn focused_panel(&self, term_cols: u16, term_rows: u16) -> Option<(usize, usize)> {
        let ChromeFocus::Sidebar { sidebar, panel } = self.focus else {
            return None;
        };
        self.panel_rects(term_cols, term_rows)
            .into_iter()
            .find(|(s, p, _)| *s == sidebar && *p == panel)
            .map(|(s, p, _)| (s, p))
    }

    /// Leave the sidebar for the content area, remembering the panel we left
    /// so a later `focus_edge` comes back to it.
    pub fn leave_sidebar(&mut self) {
        if let ChromeFocus::Sidebar { sidebar, panel } = self.focus {
            self.sidebars[sidebar].focused_panel = panel;
        }
        self.focus = ChromeFocus::Content;
    }

    /// The smallest `size` that still lets this sidebar's panels render: the
    /// largest per-panel minimum on the axis `size` measures (columns for a
    /// vertical sidebar, rows for the bottom one).
    ///
    /// This does NOT prevent a panel being dropped -- `split_panels` drops on
    /// the STACK axis, which `size` does not touch (a vertical sidebar's
    /// `bar.height` is `term_rows` whatever its width is). It is the simpler
    /// rule it looks like: never paint a plugin narrower (or shorter) than the
    /// size it says it needs. The vanish check in `resize_focused` is what
    /// keeps panels on screen.
    fn min_size(&self, i: usize) -> u16 {
        let vertical = !matches!(self.sidebars[i].edge, SidebarEdge::Bottom);
        // The frame is drawn INSIDE `size`, so the plugins' minimums are
        // minimums on the INTERIOR: a sidebar shrunk to exactly the largest of
        // them would hand that plugin a rect two columns narrower than it asked
        // for. The floor is raised by what the frame takes on this axis.
        //
        // This bounds the interactive resize only. `effective_sizes` can still
        // grant less -- it clamps against the content minimum and knows nothing
        // about frames -- which is exactly why the unframed degrade path in
        // `paint` has to keep working.
        inset_for(
            self.sidebars[i].style,
            &self.border_style,
            self.sidebars[i].edge,
        ) + self.sidebars[i]
            .panels
            .iter()
            .map(|p| {
                let (min_cols, min_rows) = p.plugin.min_size();
                if vertical {
                    min_cols
                } else {
                    min_rows
                }
            })
            .max()
            .unwrap_or(1)
            .max(1)
    }

    /// Re-target a directional resize at the focused sidebar. Returns `true` if
    /// anything actually changed.
    ///
    /// The axis decides which field moves: PERPENDICULAR to the sidebar's edge
    /// is its `size`, PARALLEL to it (the axis its panels stack along) is the
    /// focused panel's `weight`.
    ///
    /// Direction is SPATIAL, not signed by name -- the user is dragging an edge,
    /// not incrementing a number -- so `ResizeRight` grows a left sidebar and
    /// shrinks a right one, and `ResizeDown` grows the focused panel downward
    /// exactly as it grows a focused pane downward on the server.
    pub fn resize_focused(
        &mut self,
        dir: FocusDirection,
        amount: u16,
        term_cols: u16,
        term_rows: u16,
    ) -> bool {
        use FocusDirection::*;
        let Some((i, p)) = self.focused_panel(term_cols, term_rows) else {
            return false;
        };
        let edge = self.sidebars[i].edge;
        let perpendicular = match edge {
            SidebarEdge::Left | SidebarEdge::Right => matches!(dir, Left | Right),
            SidebarEdge::Bottom => matches!(dir, Up | Down),
        };

        if perpendicular {
            let grow = matches!(
                (edge, &dir),
                (SidebarEdge::Left, Right) | (SidebarEdge::Right, Left) | (SidebarEdge::Bottom, Up)
            );
            // Arithmetic starts from the EFFECTIVE size, not the stored one. A
            // sidebar whose stored 30 was granted 25 must move on the first
            // press: shrinking the stored value would land back on 25 and look
            // like a dropped keystroke.
            let current = effective_sizes(&self.geoms(), term_cols, term_rows)[i];
            let want = if grow {
                current.saturating_add(amount)
            } else {
                current.saturating_sub(amount)
            };
            return self.set_sidebar_size(i, want, term_cols, term_rows);
        }

        // Along the stack axis: the focused panel's weight. `amount` is a cell
        // count, which means nothing to a proportional weight, so a press is
        // one unit. Once a rule drag has made the weights cell counts, it
        // does mean something, and a press moves the rule `amount` cells.
        let grow = matches!(dir, Down | Right);
        if self.weights_are_cells(i, term_cols, term_rows) {
            return self.step_rule(i, p, grow, amount, term_cols, term_rows);
        }
        let old_weight = self.sidebars[i].panels[p].weight;
        let new_weight = if grow {
            old_weight.saturating_add(WEIGHT_STEP)
        } else {
            old_weight.saturating_sub(WEIGHT_STEP).max(1)
        };
        if new_weight == old_weight {
            return false;
        }
        // No panel may vanish because of a resize. `split_panels` drops a panel
        // whose share falls below its minimum, so an unbounded weight change
        // makes a NEIGHBOUR disappear -- or, shrinking, the focused panel
        // itself, which then ejects the user from the sidebar.
        let before = self.laid_out_panels(term_cols, term_rows);
        self.sidebars[i].panels[p].weight = new_weight;
        if !none_vanished(&before, &self.laid_out_panels(term_cols, term_rows)) {
            self.sidebars[i].panels[p].weight = old_weight;
            return false;
        }
        true
    }

    /// Ask for sidebar `i` to be `want` cells, under the same rules for the
    /// keyboard and the mouse. Returns `true` when the stored size changed.
    pub fn set_sidebar_size(
        &mut self,
        i: usize,
        want: u16,
        term_cols: u16,
        term_rows: u16,
    ) -> bool {
        if i >= self.sidebars.len() {
            return false;
        }
        let current = effective_sizes(&self.geoms(), term_cols, term_rows)[i];
        let want = want.max(self.min_size(i));
        let old = self.sidebars[i].size;
        let before = self.laid_out_panels(term_cols, term_rows);
        self.sidebars[i].size = want;
        let granted = effective_sizes(&self.geoms(), term_cols, term_rows)[i];
        // Refuse only when the press moves NOTHING. Rewriting the stored
        // size to a value the layout merely clamped would silently discard
        // a width the user chose at a bigger terminal, with nothing moving
        // on screen to explain it.
        //
        // The test is against `current`, not `want`: a partial grant is a
        // real move. Asking for 83 against a ceiling of 80 from a current
        // 78 gives 80, and refusing that because it is not 83 would wedge
        // the sidebar at 78 forever -- `current` is re-read from
        // `effective_sizes` every press, so the same refusal repeats. That
        // trap opens wherever the distance to the ceiling is not a whole
        // number of steps.
        if granted == current {
            self.sidebars[i].size = old;
            return false;
        }
        // Store what was GRANTED, not what was asked: a partial grant must
        // not leave an unreachable number in the config's place, and the
        // vanish check below has to run against the size actually in force.
        self.sidebars[i].size = granted;
        // A size change is not local. `effective_sizes` shares one column
        // budget between the verticals in declaration order, so growing
        // this sidebar eats the NEXT one's -- and a vertical's growth also
        // narrows `content.width`, which IS the bottom sidebar's bar, whose
        // panels are then dropped on `min_cols`. Checking only this
        // sidebar's granted size sees neither.
        if !none_vanished(&before, &self.laid_out_panels(term_cols, term_rows)) {
            self.sidebars[i].size = old;
            return false;
        }
        granted != old
    }

    /// The drag handle under a screen point. See [`geometry::drag_handle`].
    pub fn drag_handle(
        &self,
        term_cols: u16,
        term_rows: u16,
        x: u16,
        y: u16,
    ) -> Option<DragHandle> {
        drag_handle(
            &self.geoms(),
            term_cols,
            term_rows,
            &self.border_style,
            x,
            y,
        )
    }

    /// Size sidebar `i` so its inner frame line sits under the pointer at
    /// `(x, y)`. Absolute, so a dropped or coalesced motion event cannot make
    /// the size drift from the pointer. Returns `true` when the size changed.
    pub fn drag_edge_to(
        &mut self,
        i: usize,
        x: u16,
        y: u16,
        term_cols: u16,
        term_rows: u16,
    ) -> bool {
        let Some(bar) = self
            .bar_rects(term_cols, term_rows)
            .into_iter()
            .find(|(s, _)| *s == i)
            .map(|(_, r)| r)
        else {
            return false;
        };
        let want = match self.sidebars[i].edge {
            SidebarEdge::Left => (x + 1).saturating_sub(bar.x),
            SidebarEdge::Right => (bar.x + bar.width).saturating_sub(x),
            SidebarEdge::Bottom => (bar.y + bar.height).saturating_sub(y),
        };
        let want = want.min(self.size_ceiling(i, term_cols, term_rows));
        if self.set_sidebar_size(i, want, term_cols, term_rows) {
            return true;
        }
        // Refused: either nothing would move, or a panel would vanish. For a
        // growing drag the sidebar stops at the largest size that keeps every
        // panel, so that one long motion event lands on the bound instead of
        // leaving the sidebar where the previous event put it.
        let current = effective_sizes(&self.geoms(), term_cols, term_rows)[i];
        ((current + 1)..want)
            .rev()
            .any(|w| self.set_sidebar_size(i, w, term_cols, term_rows))
    }

    /// The largest size sidebar `i` can take without the layout force-hiding
    /// another sidebar. A drag asks for this at most, because a trial size
    /// past it makes `effective_sizes` log a force-hide on every motion event
    /// before the no-vanish check refuses it.
    fn size_ceiling(&self, i: usize, term_cols: u16, term_rows: u16) -> u16 {
        let sizes = effective_sizes(&self.geoms(), term_cols, term_rows);
        let vertical = |e: SidebarEdge| !matches!(e, SidebarEdge::Bottom);
        let edge = self.sidebars[i].edge;
        let others: u16 = self
            .sidebars
            .iter()
            .zip(&sizes)
            .enumerate()
            .filter(|(j, (s, _))| *j != i && vertical(s.edge) == vertical(edge))
            .map(|(_, (_, size))| *size)
            .sum();
        let (extent, floor) = if vertical(edge) {
            (term_cols, geometry::MIN_CONTENT_COLS)
        } else {
            (term_rows, geometry::MIN_CONTENT_ROWS)
        };
        extent.saturating_sub(floor).saturating_sub(others)
    }

    /// The rect of every laid-out panel of `sidebar`, by panel index.
    fn sidebar_panel_rects(
        &self,
        sidebar: usize,
        term_cols: u16,
        term_rows: u16,
    ) -> Vec<(usize, Rect)> {
        self.panel_rects(term_cols, term_rows)
            .into_iter()
            .filter(|(s, _, _)| *s == sidebar)
            .map(|(_, p, r)| (p, r))
            .collect()
    }

    /// Rewrite `sidebar`'s weights as cell counts, so that a drag can move a
    /// rule by one cell: with weights 1 and 1 no split between halves is
    /// expressible. A laid-out panel's weight becomes its extent along the
    /// stack axis; a dropped panel keeps its share of the total. Nothing moves
    /// on screen.
    ///
    /// Returns the weights it replaced, or `None` (and changes nothing) when
    /// the sidebar has fewer than two laid-out panels or the rewrite would move
    /// a panel. Rounding a dropped panel's share can change which panel the
    /// layout drops, which is why the result is compared, not assumed.
    pub fn rescale_weights_to_cells(
        &mut self,
        sidebar: usize,
        term_cols: u16,
        term_rows: u16,
    ) -> Option<Vec<u16>> {
        let sb = self.sidebars.get(sidebar)?;
        let vertical = !matches!(sb.edge, SidebarEdge::Bottom);
        let laid_out = self.sidebar_panel_rects(sidebar, term_cols, term_rows);
        if laid_out.len() < 2 {
            return None;
        }
        let old: Vec<u16> = sb.panels.iter().map(|p| p.weight).collect();
        let extent = |r: &Rect| if vertical { r.height } else { r.width };
        let total_cells: u32 = laid_out.iter().map(|(_, r)| extent(r) as u32).sum();
        let total_weight: u32 = laid_out.iter().map(|(p, _)| old[*p].max(1) as u32).sum();
        let rects_before = self.panel_rects(term_cols, term_rows);
        for (p, panel) in self.sidebars[sidebar].panels.iter_mut().enumerate() {
            panel.weight = match laid_out.iter().find(|(lp, _)| *lp == p) {
                Some((_, r)) => extent(r).max(1),
                None => {
                    let share =
                        (old[p].max(1) as u32 * total_cells + total_weight / 2) / total_weight;
                    share.clamp(1, u16::MAX as u32) as u16
                }
            };
        }
        if self.panel_rects(term_cols, term_rows) != rects_before {
            self.restore_weights(sidebar, &old);
            return None;
        }
        Some(old)
    }

    /// Put back weights [`Chrome::rescale_weights_to_cells`] replaced.
    pub fn restore_weights(&mut self, sidebar: usize, weights: &[u16]) {
        if let Some(sb) = self.sidebars.get_mut(sidebar) {
            for (panel, w) in sb.panels.iter_mut().zip(weights) {
                panel.weight = *w;
            }
        }
    }

    /// Set the weights of two neighbouring panels, refusing (and restoring)
    /// when any laid-out panel would vanish. Returns `true` when a weight
    /// changed.
    #[allow(clippy::too_many_arguments)]
    pub fn set_panel_split(
        &mut self,
        sidebar: usize,
        before: usize,
        after: usize,
        a: u16,
        b: u16,
        term_cols: u16,
        term_rows: u16,
    ) -> bool {
        let Some(sb) = self.sidebars.get(sidebar) else {
            return false;
        };
        let (Some(old_a), Some(old_b)) = (
            sb.panels.get(before).map(|p| p.weight),
            sb.panels.get(after).map(|p| p.weight),
        ) else {
            return false;
        };
        let (a, b) = (a.max(1), b.max(1));
        if (a, b) == (old_a, old_b) {
            return false;
        }
        let laid_out = self.laid_out_panels(term_cols, term_rows);
        self.sidebars[sidebar].panels[before].weight = a;
        self.sidebars[sidebar].panels[after].weight = b;
        if !none_vanished(&laid_out, &self.laid_out_panels(term_cols, term_rows)) {
            self.sidebars[sidebar].panels[before].weight = old_a;
            self.sidebars[sidebar].panels[after].weight = old_b;
            return false;
        }
        true
    }

    /// Move the rule between panels `before` and `after` to the pointer at
    /// `(x, y)`, after [`Chrome::rescale_weights_to_cells`] made weights cell
    /// counts.
    #[allow(clippy::too_many_arguments)]
    pub fn drag_rule_to(
        &mut self,
        sidebar: usize,
        before: usize,
        after: usize,
        x: u16,
        y: u16,
        term_cols: u16,
        term_rows: u16,
    ) -> bool {
        let Some(sb) = self.sidebars.get(sidebar) else {
            return false;
        };
        let vertical = !matches!(sb.edge, SidebarEdge::Bottom);
        let rects = self.sidebar_panel_rects(sidebar, term_cols, term_rows);
        let Some((_, ra)) = rects.iter().find(|(q, _)| *q == before) else {
            return false;
        };
        let (start, pointer) = if vertical { (ra.y, y) } else { (ra.x, x) };
        let want = i32::from(pointer) - i32::from(start);
        self.place_rule(sidebar, before, after, want, term_cols, term_rows)
    }

    /// Put the rule between laid-out panels `before` and `after` where
    /// `before` is `want` cells long, with weights that are cell counts. Each
    /// panel keeps at least its minimum on the stack axis, so a request past
    /// it stops at the minimum instead of being refused far from it.
    fn place_rule(
        &mut self,
        sidebar: usize,
        before: usize,
        after: usize,
        want: i32,
        term_cols: u16,
        term_rows: u16,
    ) -> bool {
        let Some(sb) = self.sidebars.get(sidebar) else {
            return false;
        };
        let vertical = !matches!(sb.edge, SidebarEdge::Bottom);
        let rects = self.sidebar_panel_rects(sidebar, term_cols, term_rows);
        let rect_of = |p: usize| rects.iter().find(|(q, _)| *q == p).map(|(_, r)| *r);
        let (Some(ra), Some(rb)) = (rect_of(before), rect_of(after)) else {
            return false;
        };
        let min_of = |p: usize| {
            let (cols, rows) = sb.panels[p].plugin.min_size();
            if vertical { rows } else { cols }.max(1)
        };
        let (a, b) = if vertical {
            (ra.height, rb.height)
        } else {
            (ra.width, rb.width)
        };
        let (min_a, min_b) = (min_of(before), min_of(after));
        let span = a + b;
        if span < min_a + min_b {
            return false;
        }
        let new_a = want.clamp(i32::from(min_a), i32::from(span - min_b)) as u16;
        if new_a == a {
            return false;
        }
        self.set_panel_split(
            sidebar,
            before,
            after,
            new_a,
            span - new_a,
            term_cols,
            term_rows,
        )
    }

    /// Whether every laid-out panel of sidebar `i` has a weight equal to its
    /// extent, as a rule drag leaves them.
    fn weights_are_cells(&self, i: usize, term_cols: u16, term_rows: u16) -> bool {
        let vertical = !matches!(self.sidebars[i].edge, SidebarEdge::Bottom);
        let rects = self.sidebar_panel_rects(i, term_cols, term_rows);
        rects.len() >= 2
            && rects.iter().all(|(p, r)| {
                self.sidebars[i].panels[*p].weight == if vertical { r.height } else { r.width }
            })
    }

    /// Grow or shrink laid-out panel `p` by `cells` against its next laid-out
    /// neighbour (the previous one for the last panel), with weights that are
    /// cell counts.
    fn step_rule(
        &mut self,
        i: usize,
        p: usize,
        grow: bool,
        cells: u16,
        term_cols: u16,
        term_rows: u16,
    ) -> bool {
        let vertical = !matches!(self.sidebars[i].edge, SidebarEdge::Bottom);
        let rects = self.sidebar_panel_rects(i, term_cols, term_rows);
        let Some(pos) = rects.iter().position(|(q, _)| *q == p) else {
            return false;
        };
        let (before, after) = match (rects.get(pos + 1), pos.checked_sub(1)) {
            (Some(&(next, _)), _) => (p, next),
            (None, Some(prev)) => (rects[prev].0, p),
            (None, None) => return false,
        };
        let extent = |r: &Rect| i32::from(if vertical { r.height } else { r.width });
        let Some((_, rb)) = rects.iter().find(|(q, _)| *q == before) else {
            return false;
        };
        let delta = i32::from(cells.max(1));
        let towards_before = (before == p) == grow;
        let want = extent(rb) + if towards_before { delta } else { -delta };
        self.place_rule(i, before, after, want, term_cols, term_rows)
    }

    /// The `(sidebar, panel)` pairs currently laid out, for the no-vanish check.
    fn laid_out_panels(&self, term_cols: u16, term_rows: u16) -> Vec<(usize, usize)> {
        self.panel_rects(term_cols, term_rows)
            .into_iter()
            .map(|(s, p, _)| (s, p))
            .collect()
    }
}

/// One press of a directional resize, in weight units.
const WEIGHT_STEP: u16 = 1;

/// Whether every panel laid out before a resize is still laid out after it.
///
/// A SUBSET test, not equality: a panel APPEARING is a resize rescuing one that
/// did not fit, and refusing that would trap the user. A config (or a persisted
/// state, or a terminal that shrank) can leave a sidebar force-hidden or a panel
/// dropped, and shrinking back is exactly how it is recovered -- under an
/// equality test the recovering press would be refused for changing the set.
fn none_vanished(before: &[(usize, usize)], after: &[(usize, usize)]) -> bool {
    before.iter().all(|p| after.contains(p))
}

/// Intercept a directional resize command. Returns `true` when the chrome
/// consumed it and it must NOT be forwarded to the server.
///
/// Consumed means consumed: a resize clamped to a no-op is swallowed, never
/// leaked to the server as a pane resize the user cannot see. With focus on the
/// content -- including every client with no sidebar configured -- this returns
/// `false` and the command forwards exactly as before.
pub fn intercept_resize(
    chrome: &mut Chrome,
    dir: FocusDirection,
    amount: u16,
    term_cols: u16,
    term_rows: u16,
) -> bool {
    // Same stranded-focus release as `intercept_focus`, for the same reason: a
    // SIGWINCH between the prefix and the chord key can force-hide the sidebar
    // while `chrome.focus` still names it.
    if matches!(chrome.focus, ChromeFocus::Sidebar { .. })
        && chrome.focused_panel(term_cols, term_rows).is_none()
    {
        log::debug!("sidebar: resize focus was stranded by a resize; releasing it to the content");
        chrome.leave_sidebar();
    }
    if !matches!(chrome.focus, ChromeFocus::Sidebar { .. }) {
        return false;
    }
    let described = format!("{dir:?}");
    let changed = chrome.resize_focused(dir, amount, term_cols, term_rows);
    log::debug!("sidebar: resize {described} by {amount} -> changed={changed}");
    true
}

/// The largest border inset the server can apply to a pane on one side.
///
/// `focused_pane_rect` is the pane's interior, so an edge pane's reported rect
/// is short of the pane area by the border width. Both border styles inset by
/// at most one cell per side: zellij-style is 1 all round when the pane is big
/// enough, tmux-style is 1 row at the top when the pane has a stack tab bar and
/// 0 columns either side.
///
/// 1 is exactly right and 2 would be a bug, not merely a looser bound.
/// `layout::MIN_PANE_SIZE` is 2, so a 2-column pane is legal; under tmux-style
/// (`x_off == 0`) its RIGHT neighbour's interior then begins at `rect.x == 2`,
/// and a tolerance of 2 would call that non-edge pane "at the left edge" and
/// steal its `PaneFocusLeft`. Widening this constant needs that case rechecked.
const BORDER_INSET: u16 = 1;

/// Intercept a directional focus command. Returns `true` when the command was
/// consumed by the chrome and must NOT be forwarded to the server.
///
/// Edge tests run against `pane_area` -- the content rect minus the status-bar
/// row -- because using the content rect directly is off by one: the server
/// spends its last row on the status bar, so the bottom-most pane never reaches
/// the content rect's final row.
///
/// That row is always the last one. `status_bar_position` is NOT honoured by
/// the server, so `Top` and `Bottom` produce an identical `pane_area`.
///
/// Nothing inside a sidebar ever falls through to the server: a direction with
/// nowhere to go is a swallowed no-op, never a leaked `PaneFocus*`.
///
/// `frame` is the `(cols, rows)` of the server frame `pane_rect` arrived with.
/// When it is given, the right and bottom edges are measured against that frame
/// instead of `pane_area`. The two differ when a smaller client shares the
/// session: the server then composites at the smallest attached size, so the
/// rightmost pane ends at the FRAME's right edge, short of this client's pane
/// area, and the edge test against `pane_area` never fires for it. `None`
/// keeps `pane_area`, which is right for a rect that is not from a server
/// frame, such as a View cell.
pub fn intercept_focus(
    chrome: &mut Chrome,
    dir: FocusDirection,
    pane_rect: Option<&crate::protocol::PaneRect>,
    frame: Option<(u16, u16)>,
    term_cols: u16,
    term_rows: u16,
    status_bar: &StatusBarPosition,
) -> bool {
    use FocusDirection::*;

    // The key path resolves focus through `focused_panel`, but a command can
    // reach here without passing through it -- a SIGWINCH landing between the
    // prefix and the chord key force-hides the sidebar while `chrome.focus`
    // still names it. Release it here too, or `Prefix p h` would be swallowed
    // with no sidebar on screen.
    if matches!(chrome.focus, ChromeFocus::Sidebar { .. })
        && chrome.focused_panel(term_cols, term_rows).is_none()
    {
        log::debug!("sidebar: focus was stranded by a resize; releasing it to the content");
        chrome.leave_sidebar();
    }

    match chrome.focus {
        ChromeFocus::Sidebar { sidebar, panel } => {
            let edge = chrome.sidebars[sidebar].edge;
            let toward_content = matches!(
                (edge, &dir),
                (SidebarEdge::Left, Right) | (SidebarEdge::Right, Left) | (SidebarEdge::Bottom, Up)
            );
            if toward_content {
                chrome.leave_sidebar();
                return true;
            }
            // Along the stack axis: vertical sidebars stack vertically, the
            // bottom sidebar stacks horizontally.
            let along_stack = match edge {
                SidebarEdge::Left | SidebarEdge::Right => matches!(dir, Up | Down),
                SidebarEdge::Bottom => matches!(dir, Left | Right),
            };
            if along_stack {
                // Walk `panel_rects`, not `panels`: `split_panels` DROPS a panel
                // whose share falls below its `min_size`, so the laid-out indices
                // can be non-contiguous and `panel + 1` may name a panel that is
                // never painted. `focus_edge` and `cycle_focus` both walk the
                // rects; this matches them.
                let rects = chrome.panel_rects(term_cols, term_rows);
                let mine: Vec<usize> = rects
                    .iter()
                    .filter(|(s, _, _)| *s == sidebar)
                    .map(|(_, p, _)| *p)
                    .collect();
                let next = match mine.iter().position(|p| *p == panel) {
                    Some(i) if matches!(dir, Down | Right) => {
                        mine.get(i + 1).copied().unwrap_or(panel)
                    }
                    Some(i) => i.checked_sub(1).map(|j| mine[j]).unwrap_or(panel),
                    // Focus is on a panel that is not laid out. The release above
                    // makes this unreachable; stay put rather than guess.
                    None => panel,
                };
                chrome.focus = ChromeFocus::Sidebar {
                    sidebar,
                    panel: next,
                };
                chrome.sidebars[sidebar].focused_panel = next;
            }
            // Everything else inside a sidebar is a swallowed no-op: never
            // fall through to another sidebar, never reach the server.
            true
        }
        ChromeFocus::Content => {
            let Some(rect) = pane_rect else {
                // Never guess: forward.
                return false;
            };
            let pa = chrome.pane_area(term_cols, term_rows, status_bar);
            // `pane_rect` is content-relative; `pane_area` is screen-absolute.
            // Compare in content-relative space.
            let content = chrome.content_rect(term_cols, term_rows);
            let pa_rel_y = pa.y.saturating_sub(content.y);
            // The server spends the frame's last row on its status bar, as it
            // does the content rect's, so the frame's pane area is one row
            // shorter than the frame.
            let (pa_width, pa_height) = match frame {
                Some((cols, rows)) => (cols, rows.saturating_sub(1)),
                None => (pa.width, pa.height),
            };
            // The server reports the pane's INTERIOR (see the `focused_pane_rect`
            // construction in `build_composite`: the pane rect inset by the
            // border), so an edge pane's interior sits BORDER_INSET cells inside
            // the pane area, not flush against it. Testing for equality here is
            // how this silently never fires with borders on -- the default.
            let at_edge = match dir {
                Left => rect.x <= BORDER_INSET,
                Right => rect.x + rect.width + BORDER_INSET >= pa_width,
                Up => rect.y <= pa_rel_y + BORDER_INSET,
                Down => rect.y + rect.height + BORDER_INSET >= pa_rel_y + pa_height,
            };
            // In Monocle or under zoom the rect touches every edge, so the edge
            // test alone would take every direction into the sidebar while the
            // server still has panes that way.
            if !at_edge || rect.neighbors.toward(&dir) {
                return false;
            }
            let edge = match dir {
                Left => SidebarEdge::Left,
                Right => SidebarEdge::Right,
                Down => SidebarEdge::Bottom,
                // No `Top` variant exists; the request asked for left, right
                // and bottom. Written generically so adding one costs nothing.
                Up => return false,
            };
            let Some(si) = chrome.sidebar_on(edge, term_cols, term_rows) else {
                return false;
            };
            let rects = chrome.panel_rects(term_cols, term_rows);
            let mine: Vec<usize> = rects
                .iter()
                .filter(|(s, _, _)| *s == si)
                .map(|(_, p, _)| *p)
                .collect();
            let Some(&first) = mine.first() else {
                // The sidebar takes space but every panel was dropped for being
                // below its minimum: there is nothing to focus. Forward.
                return false;
            };
            // Return to the panel the user last left, as `focus_edge` does, and
            // fall back to the first one. Picking by the departing pane's
            // position instead makes the landing panel depend on the pane
            // layout: a full-height pane always lands on whichever panel spans
            // the middle row, never on the remembered one.
            let want = chrome.sidebars[si].focused_panel;
            let pi = if mine.contains(&want) { want } else { first };
            chrome.focus = ChromeFocus::Sidebar {
                sidebar: si,
                panel: pi,
            };
            chrome.sidebars[si].focused_panel = pi;
            true
        }
    }
}

#[cfg(test)]
mod focus_tests {
    use super::*;
    use crate::config::sidebar::{PanelConfig, SidebarConfig};
    use crate::protocol::{CellColor, PaneRect};
    use crate::server::layout::FocusDirection;

    fn chrome_with(edge: SidebarEdge, size: u16) -> Chrome {
        Chrome::from_config(&[SidebarConfig {
            edge,
            size,
            visible: true,
            style: Default::default(),
            collapse_to_strip: false,
            panel: vec![PanelConfig {
                editor: None,
                icons: None,
                command: None,
                plugin: "placeholder".into(),
                weight: 1,
            }],
        }])
    }

    /// A `files` panel that already has a directory, so it wants ticking.
    /// `placeholder` never does, which is what makes it useless here.
    fn chrome_with_a_polling_panel() -> Chrome {
        let mut c = Chrome::from_config(&[SidebarConfig {
            edge: SidebarEdge::Left,
            size: 30,
            visible: true,
            style: Default::default(),
            collapse_to_strip: false,
            panel: vec![PanelConfig {
                editor: None,
                icons: None,
                command: None,
                plugin: "files".into(),
                weight: 1,
            }],
        }]);
        c.broadcast(&PluginEvent::FocusedCwd {
            conn: crate::client::registry::ConnId::Local,
            cwd: Some("/w".into()),
        });
        c
    }

    #[test]
    fn a_polling_panel_arms_the_timer_and_a_hidden_one_does_not() {
        let mut c = chrome_with_a_polling_panel();
        assert!(
            c.next_poll(100, 30).is_some(),
            "a visible panel that polls must arm the client's timer"
        );
        c.sidebars[0].visible = false;
        assert_eq!(
            c.next_poll(100, 30),
            None,
            "a hidden sidebar still woke the client's event loop on a timer"
        );
    }

    /// The same rule as `on_size`: a terminal too small to place the panel
    /// places nothing, so there is nothing to tick.
    #[test]
    fn a_terminal_too_small_to_place_the_panel_arms_no_timer() {
        let c = chrome_with_a_polling_panel();
        assert_eq!(c.next_poll(10, 3), None);
    }

    /// A panel with no plugin that polls must not arm it either.
    #[test]
    fn a_sidebar_of_event_driven_panels_arms_no_timer() {
        let c = chrome_with(SidebarEdge::Left, 30);
        assert_eq!(c.next_poll(100, 30), None);
    }

    fn chrome_with_panels(edge: SidebarEdge, size: u16, n: usize) -> Chrome {
        Chrome::from_config(&[SidebarConfig {
            edge,
            size,
            visible: true,
            style: Default::default(),
            collapse_to_strip: false,
            panel: (0..n)
                .map(|_| PanelConfig {
                    editor: None,
                    icons: None,
                    command: None,
                    plugin: "placeholder".into(),
                    weight: 1,
                })
                .collect(),
        }])
    }

    /// The cell the renderer holds at the centre of the collapse chip after a
    /// `paint` of the first sidebar.
    fn painted_chip_glyph(c: &Chrome, theme: &CompositorTheme) -> RenderCell {
        let (cols, rows) = (60, 20);
        let mut renderer = Renderer::new(cols, rows);
        c.paint(&mut renderer, cols, rows, theme, None).unwrap();
        let (_, bar) = c.bar_rects(cols, rows)[0];
        let chip = collapse_button(
            c.sidebars[0].style,
            &c.border_style,
            c.sidebars[0].edge,
            bar,
        )
        .expect("a chip");
        renderer.front_buffer()[chip.y as usize][(chip.x + chip.width / 2) as usize].clone()
    }

    fn styled_chrome(edge: SidebarEdge, style: SidebarStyle, size: u16) -> Chrome {
        let mut c = chrome_with_panels(edge, size, 2);
        c.sidebars[0].style = style;
        c
    }

    fn focus_panel(c: &mut Chrome, panel: usize) {
        c.focus = ChromeFocus::Sidebar { sidebar: 0, panel };
    }

    #[test]
    fn the_chip_inverts_only_when_the_lit_panel_owns_its_header_row() {
        let theme = CompositorTheme::default();
        let mut c = chrome_with_panels(SidebarEdge::Bottom, 6, 2);

        c.focus = ChromeFocus::Content;
        let idle = painted_chip_glyph(&c, &theme);
        assert_eq!(idle.bg, theme.sidebar_button_bg);

        // The chip sits at the stack's far end, over the LAST panel's header.
        focus_panel(&mut c, 0);
        let elsewhere = painted_chip_glyph(&c, &theme);
        assert_eq!(
            elsewhere.bg, theme.sidebar_button_bg,
            "another panel's focus"
        );

        focus_panel(&mut c, 1);
        let on_bar = painted_chip_glyph(&c, &theme);
        assert_eq!(on_bar.bg, theme.sidebar_header_active_fg);
        assert_eq!(on_bar.fg, theme.sidebar_header_active_bg);
        assert_ne!(on_bar.bg, theme.sidebar_header_active_bg);
    }

    /// On a left or right sidebar the chip is on the last row, never over a
    /// header, even though both stacked panels share its columns.
    #[test]
    fn a_side_sidebars_chip_is_never_inverted() {
        let theme = CompositorTheme::default();
        for edge in [SidebarEdge::Left, SidebarEdge::Right] {
            for style in [SidebarStyle::Boxed, SidebarStyle::Flat] {
                let mut c = styled_chrome(edge, style, 30);
                for panel in 0..2 {
                    focus_panel(&mut c, panel);
                    let chip = painted_chip_glyph(&c, &theme);
                    assert_eq!(
                        chip.bg, theme.sidebar_button_bg,
                        "{edge:?} {style:?} panel {panel}"
                    );
                }
            }
        }
    }

    fn placeholder_then_sessions(edge: SidebarEdge, style: SidebarStyle, size: u16) -> Chrome {
        let panel = |plugin: &str| PanelConfig {
            editor: None,
            icons: None,
            command: None,
            plugin: plugin.into(),
            weight: 1,
        };
        let mut c = Chrome::from_config(&[SidebarConfig {
            edge,
            size,
            visible: true,
            style,
            collapse_to_strip: false,
            panel: vec![panel("placeholder"), panel("sessions")],
        }]);
        c.broadcast(&PluginEvent::SessionTree {
            conn: crate::client::registry::ConnId::Local,
            folders: Vec::new(),
            unfiled: vec![crate::protocol::SessionTreeEntry {
                name: "alpha".into(),
                tabs: Vec::new(),
                is_current: false,
                client_count: 0,
            }],
            dormant: Vec::new(),
        });
        c
    }

    /// Each laid-out panel's header row as painted, how many rows carry the
    /// selection band, and whether the band's name is in the bright colour.
    fn painted_panels(c: &Chrome, theme: &CompositorTheme) -> Vec<(Vec<CellColor>, usize, bool)> {
        let (cols, rows) = (100, 30);
        let mut renderer = Renderer::new(cols, rows);
        c.paint(&mut renderer, cols, rows, theme, None).unwrap();
        let screen = renderer.front_buffer();
        let (_, bar) = c.bar_rects(cols, rows)[0];
        let sb = &c.sidebars[0];
        let chip = collapse_button(sb.style, &c.border_style, sb.edge, bar);
        let under_chip =
            |x: u16, y: u16| chip.is_some_and(|b| y == b.y && (b.x..b.x + b.width).contains(&x));
        c.panel_rects(cols, rows)
            .into_iter()
            .map(|(_, _, r)| {
                let span = r.x as usize..(r.x + r.width) as usize;
                let header = (r.x..r.x + r.width)
                    .filter(|&x| !under_chip(x, r.y))
                    .map(|x| screen[r.y as usize][x as usize].bg.clone())
                    .collect();
                let band: Vec<&[RenderCell]> = (r.y..r.y + r.height)
                    .map(|y| &screen[y as usize][span.clone()])
                    .filter(|row| row.iter().all(|c| c.bg == theme.sidebar_selection_bg))
                    .collect();
                let bright = band
                    .iter()
                    .any(|row| row.iter().any(|c| c.fg == theme.sidebar_name_selected_fg));
                (header, band.len(), bright)
            })
            .collect()
    }

    #[test]
    fn the_panel_the_sidebar_returns_to_keeps_its_lit_header_without_the_keyboard() {
        let theme = CompositorTheme::default();
        let lit = |h: &[CellColor]| h.iter().all(|bg| *bg == theme.sidebar_header_active_bg);
        let dim = |h: &[CellColor]| h.iter().all(|bg| *bg == theme.sidebar_header_bg);
        for (edge, size) in [(SidebarEdge::Left, 30), (SidebarEdge::Bottom, 10)] {
            for style in [SidebarStyle::Boxed, SidebarStyle::Flat] {
                let case = format!("{edge:?} {style:?}");
                let mut c = placeholder_then_sessions(edge, style, size);

                focus_panel(&mut c, 1);
                let held = painted_panels(&c, &theme);
                assert_eq!(held.len(), 2, "{case}: both panels laid out");
                assert!(dim(&held[0].0) && lit(&held[1].0), "{case}: focused");
                assert_eq!(held[1].1, 1, "{case}: one selected row");
                assert!(held[1].2, "{case}: the keyboard brightens the name");

                c.leave_sidebar();
                assert_eq!(c.focus, ChromeFocus::Content, "{case}");
                assert_eq!(c.sidebars[0].focused_panel, 1, "{case}");
                let left = painted_panels(&c, &theme);
                assert!(lit(&left[1].0), "{case}: the returned-to panel's header");
                assert!(dim(&left[0].0), "{case}: its sibling's header");
                assert_eq!(left[1].1, 1, "{case}: the selection band stays");
                assert!(!left[1].2, "{case}: no bright name without the keyboard");
            }
        }

        let mut c = chrome_with_panels(SidebarEdge::Bottom, 2, 2);
        let (_, bar) = c.bar_rects(100, 30)[0];
        let sb = &c.sidebars[0];
        assert!(
            !frame_for(sb.style, &c.border_style, sb.edge, bar).framed,
            "the bar is too small for a frame"
        );
        focus_panel(&mut c, 1);
        c.leave_sidebar();
        let unframed = painted_panels(&c, &theme);
        assert_eq!(unframed.len(), 2, "unframed: both panels laid out");
        assert!(
            lit(&unframed[1].0),
            "unframed: the returned-to panel's header"
        );
        assert!(dim(&unframed[0].0), "unframed: its sibling's header");
    }

    #[test]
    fn a_lit_header_of_an_unfocused_bottom_sidebar_inverts_the_chip() {
        let theme = CompositorTheme::default();
        let mut c = chrome_with_panels(SidebarEdge::Bottom, 6, 2);
        c.sidebars[0].focused_panel = 1;
        let chip = painted_chip_glyph(&c, &theme);
        assert_eq!(chip.bg, theme.sidebar_header_active_fg);
        assert_eq!(chip.fg, theme.sidebar_header_active_bg);
    }

    #[test]
    fn a_flat_bottom_sidebars_chip_inverts_on_the_last_panel_only() {
        let theme = CompositorTheme::default();
        let mut c = styled_chrome(SidebarEdge::Bottom, SidebarStyle::Flat, 6);
        focus_panel(&mut c, 0);
        assert_eq!(painted_chip_glyph(&c, &theme).bg, theme.sidebar_button_bg);
        focus_panel(&mut c, 1);
        assert_eq!(
            painted_chip_glyph(&c, &theme).bg,
            theme.sidebar_header_active_fg
        );
    }

    #[test]
    fn toggling_a_sidebar_off_releases_the_keyboard() {
        let mut c = chrome_with(SidebarEdge::Left, 30);
        assert!(c.focus_edge(SidebarEdge::Left, 100, 30));
        assert!(c.toggle_edge(SidebarEdge::Left));
        assert!(!c.sidebars[0].visible);
        assert_eq!(
            c.focus,
            ChromeFocus::Content,
            "hiding the focused sidebar left the keyboard in an invisible panel"
        );
    }

    #[test]
    fn toggling_an_edge_with_no_sidebar_changes_nothing() {
        let mut c = chrome_with(SidebarEdge::Left, 30);
        assert!(!c.toggle_edge(SidebarEdge::Bottom));
        assert!(c.sidebars[0].visible);
    }

    #[test]
    fn focus_edge_reopens_a_hidden_sidebar() {
        let mut c = chrome_with(SidebarEdge::Left, 30);
        c.sidebars[0].visible = false;
        assert!(c.focus_edge(SidebarEdge::Left, 100, 30));
        assert!(c.sidebars[0].visible);
        assert_eq!(
            c.focus,
            ChromeFocus::Sidebar {
                sidebar: 0,
                panel: 0
            }
        );
    }

    #[test]
    fn focus_edge_returns_to_the_panel_you_left() {
        let mut c = chrome_with_panels(SidebarEdge::Left, 30, 3);
        c.focus = ChromeFocus::Sidebar {
            sidebar: 0,
            panel: 2,
        };
        c.leave_sidebar();
        assert_eq!(c.focus, ChromeFocus::Content);
        assert!(c.focus_edge(SidebarEdge::Left, 100, 30));
        assert_eq!(
            c.focus,
            ChromeFocus::Sidebar {
                sidebar: 0,
                panel: 2
            },
            "re-entering reset to the first panel instead of the remembered one"
        );
    }

    #[test]
    fn focus_edge_refuses_a_sidebar_too_wide_for_the_terminal() {
        // 18 columns cannot hold a 30-wide sidebar AND MIN_CONTENT_COLS, so
        // `effective_sizes` force-hides it. Focusing it anyway would swallow
        // every keystroke into a panel that is not on screen.
        let mut c = chrome_with(SidebarEdge::Left, 30);
        c.sidebars[0].visible = false;
        assert!(!c.focus_edge(SidebarEdge::Left, 18, 30));
        assert_eq!(c.focus, ChromeFocus::Content);
        assert!(!c.sidebars[0].visible, "visibility was not restored");
    }

    #[test]
    fn cycle_walks_every_panel_then_returns_to_the_content() {
        let mut c = Chrome::from_config(&[
            SidebarConfig {
                edge: SidebarEdge::Left,
                size: 30,
                visible: true,
                style: Default::default(),
                collapse_to_strip: false,
                panel: vec![
                    PanelConfig {
                        editor: None,
                        icons: None,
                        command: None,
                        plugin: "placeholder".into(),
                        weight: 1,
                    },
                    PanelConfig {
                        editor: None,
                        icons: None,
                        command: None,
                        plugin: "placeholder".into(),
                        weight: 1,
                    },
                ],
            },
            SidebarConfig {
                edge: SidebarEdge::Right,
                size: 20,
                visible: true,
                style: Default::default(),
                collapse_to_strip: false,
                panel: vec![PanelConfig {
                    editor: None,
                    icons: None,
                    command: None,
                    plugin: "placeholder".into(),
                    weight: 1,
                }],
            },
        ]);
        let mut seen = Vec::new();
        for _ in 0..4 {
            c.cycle_focus(120, 30);
            seen.push(c.focus);
        }
        assert_eq!(
            seen,
            vec![
                ChromeFocus::Sidebar {
                    sidebar: 0,
                    panel: 0
                },
                ChromeFocus::Sidebar {
                    sidebar: 0,
                    panel: 1
                },
                ChromeFocus::Sidebar {
                    sidebar: 1,
                    panel: 0
                },
                ChromeFocus::Content,
            ]
        );
    }

    #[test]
    fn cycle_with_no_sidebar_stays_on_the_content() {
        let mut c = Chrome::from_config(&[]);
        c.cycle_focus(100, 30);
        assert_eq!(c.focus, ChromeFocus::Content);
    }

    #[test]
    fn a_focus_stranded_by_a_resize_is_not_reported_as_focused() {
        // The sidebar fits at 100 columns and is force-hidden at 18. Focus is
        // plain indices, so it survives the resize pointing at a panel that is
        // no longer laid out; every keyboard path must see `None` here rather
        // than index into `sidebars` and feed keys to an invisible panel.
        let mut c = chrome_with(SidebarEdge::Left, 30);
        assert!(c.focus_edge(SidebarEdge::Left, 100, 30));
        assert_eq!(c.focused_panel(100, 30), Some((0, 0)));
        assert_eq!(c.focused_panel(18, 30), None);
    }

    #[test]
    fn the_bottom_edge_test_uses_the_pane_area_not_the_content_rect() {
        // The discriminating case for `pane_area`. Content is 25 tall (30 rows
        // minus a 5-row bottom sidebar); with the status bar on the last row the
        // pane area is rows 0..24, so the bottom pane's INTERIOR ends at row 23
        // (24 minus its border). Measuring against the content rect instead
        // looks for row 24 and misses -- `Alt+j` would never enter the sidebar.
        let mut c = chrome_with(SidebarEdge::Bottom, 5);
        let pane = PaneRect {
            x: 1,
            y: 1,
            width: 98,
            height: 22,
            ..Default::default()
        };
        assert!(intercept_focus(
            &mut c,
            FocusDirection::Down,
            Some(&pane),
            None,
            100,
            30,
            &StatusBarPosition::Bottom
        ));
        assert_eq!(
            c.focus,
            ChromeFocus::Sidebar {
                sidebar: 0,
                panel: 0
            }
        );
    }

    #[test]
    fn a_bordered_edge_pane_still_counts_as_being_at_the_edge() {
        // The server reports the pane's INTERIOR, so with the default border an
        // edge pane's rect starts at x=1, never x=0. Testing for equality is how
        // this silently never fires in the configuration everyone actually runs.
        let mut c = chrome_with(SidebarEdge::Left, 30);
        let pane = PaneRect {
            x: 1,
            y: 1,
            width: 68,
            height: 27,
            ..Default::default()
        };
        assert!(intercept_focus(
            &mut c,
            FocusDirection::Left,
            Some(&pane),
            None,
            100,
            30,
            &StatusBarPosition::Bottom
        ));
        assert_eq!(
            c.focus,
            ChromeFocus::Sidebar {
                sidebar: 0,
                panel: 0
            }
        );
    }

    #[test]
    fn the_border_tolerance_does_not_swallow_a_real_neighbour() {
        // The mirror of the test above: a one-cell tolerance must not turn the
        // RIGHT half of a split into "at the left edge". Bordered rects, as the
        // server actually reports them.
        let mut c = chrome_with(SidebarEdge::Left, 30);
        let right_half = PaneRect {
            x: 36,
            y: 1,
            width: 33,
            height: 27,
            ..Default::default()
        };
        assert!(!intercept_focus(
            &mut c,
            FocusDirection::Left,
            Some(&right_half),
            None,
            100,
            30,
            &StatusBarPosition::Bottom
        ));
        assert_eq!(c.focus, ChromeFocus::Content);
        // ... and the LEFT half of the same split is not "at the right edge".
        let left_half = PaneRect {
            x: 1,
            y: 1,
            width: 33,
            height: 27,
            ..Default::default()
        };
        assert!(!intercept_focus(
            &mut c,
            FocusDirection::Right,
            Some(&left_half),
            None,
            100,
            30,
            &StatusBarPosition::Bottom
        ));
    }

    fn enter_left(c: &mut Chrome, pane: &PaneRect) {
        assert!(intercept_focus(
            c,
            FocusDirection::Left,
            Some(pane),
            None,
            100,
            30,
            &StatusBarPosition::Bottom
        ));
    }

    #[test]
    fn entering_a_stacked_sidebar_lands_on_the_first_panel_by_default() {
        // Panel 1 spans the lower half, beside both of these panes.
        let mut c = chrome_with_panels(SidebarEdge::Left, 30, 2);
        for pane in [
            PaneRect {
                x: 1,
                y: 1,
                width: 68,
                height: 27,
                ..Default::default()
            },
            PaneRect {
                x: 1,
                y: 16,
                width: 68,
                height: 12,
                ..Default::default()
            },
        ] {
            enter_left(&mut c, &pane);
            assert_eq!(
                c.focus,
                ChromeFocus::Sidebar {
                    sidebar: 0,
                    panel: 0
                }
            );
            c.leave_sidebar();
        }
    }

    #[test]
    fn entering_a_stacked_sidebar_returns_to_the_panel_last_left() {
        let mut c = chrome_with_panels(SidebarEdge::Left, 30, 2);
        let top = PaneRect {
            x: 1,
            y: 1,
            width: 68,
            height: 12,
            ..Default::default()
        };
        enter_left(&mut c, &top);
        assert!(intercept_focus(
            &mut c,
            FocusDirection::Down,
            None,
            None,
            100,
            30,
            &StatusBarPosition::Bottom
        ));
        assert!(intercept_focus(
            &mut c,
            FocusDirection::Right,
            None,
            None,
            100,
            30,
            &StatusBarPosition::Bottom
        ));
        assert_eq!(c.focus, ChromeFocus::Content);

        enter_left(&mut c, &top);
        assert_eq!(
            c.focus,
            ChromeFocus::Sidebar {
                sidebar: 0,
                panel: 1
            }
        );
    }

    #[test]
    fn a_focus_stranded_by_a_resize_is_released_rather_than_swallowing_the_command() {
        // Review minor 2: the key path releases stranded focus via
        // `focused_panel`, but a command can reach `intercept_focus` without
        // passing through it -- a SIGWINCH between the prefix and the chord key.
        // At 18 columns the sidebar is force-hidden, so `Prefix p h` must be
        // FORWARDED (there is no sidebar on screen to enter), not swallowed.
        let mut c = chrome_with(SidebarEdge::Left, 30);
        c.focus = ChromeFocus::Sidebar {
            sidebar: 0,
            panel: 0,
        };
        let pane = PaneRect {
            x: 1,
            y: 1,
            width: 16,
            height: 27,
            ..Default::default()
        };
        assert!(!intercept_focus(
            &mut c,
            FocusDirection::Left,
            Some(&pane),
            None,
            18,
            30,
            &StatusBarPosition::Bottom
        ));
        assert_eq!(c.focus, ChromeFocus::Content);
    }

    #[test]
    fn the_stack_walk_skips_a_panel_that_was_dropped_for_being_too_small() {
        // Review minor 3: `split_panels` drops a panel below its `min_size`, so
        // the laid-out indices are non-contiguous. Walking `panels.len()` would
        // move focus onto index 1 -- a panel that is never painted.
        //
        // The placeholder's min is (8, 2). The fixture used to be 5 rows; the
        // frame now takes two of those for the box and one more for each rule
        // between panels, so 5 rows leave a single content row and everything
        // but the last panel is dropped. 10 rows restore the original shape: an
        // 8-row interior, 6 rows of content after two rules, and the middle
        // panel's weighted share of those is 0 -- so it alone is dropped and
        // only panels 0 and 2 are laid out.
        let mut c = Chrome::from_config(&[SidebarConfig {
            edge: SidebarEdge::Left,
            size: 30,
            visible: true,
            style: Default::default(),
            collapse_to_strip: false,
            panel: vec![
                PanelConfig {
                    editor: None,
                    icons: None,
                    command: None,
                    plugin: "placeholder".into(),
                    weight: 10,
                },
                PanelConfig {
                    editor: None,
                    icons: None,
                    command: None,
                    plugin: "placeholder".into(),
                    weight: 1,
                },
                PanelConfig {
                    editor: None,
                    icons: None,
                    command: None,
                    plugin: "placeholder".into(),
                    weight: 10,
                },
            ],
        }]);
        let laid_out: Vec<usize> = c
            .panel_rects(100, 10)
            .into_iter()
            .map(|(_, p, _)| p)
            .collect();
        assert_eq!(laid_out, vec![0, 2], "the fixture no longer drops panel 1");

        c.focus = ChromeFocus::Sidebar {
            sidebar: 0,
            panel: 0,
        };
        assert!(intercept_focus(
            &mut c,
            FocusDirection::Down,
            None,
            None,
            100,
            10,
            &StatusBarPosition::Bottom
        ));
        assert_eq!(
            c.focus,
            ChromeFocus::Sidebar {
                sidebar: 0,
                panel: 2
            },
            "the walk landed on the dropped panel instead of skipping it"
        );
        // ... and back up again, skipping it in the other direction too.
        assert!(intercept_focus(
            &mut c,
            FocusDirection::Up,
            None,
            None,
            100,
            10,
            &StatusBarPosition::Bottom
        ));
        assert_eq!(
            c.focus,
            ChromeFocus::Sidebar {
                sidebar: 0,
                panel: 0
            }
        );
    }

    #[test]
    fn moving_left_from_the_leftmost_pane_enters_a_left_sidebar() {
        let mut c = chrome_with(SidebarEdge::Left, 30);
        // Content is 70 wide at x=30; pane_area drops the bottom status row.
        let pane = PaneRect {
            x: 0,
            y: 0,
            width: 35,
            height: 29,
            ..Default::default()
        };
        assert!(intercept_focus(
            &mut c,
            FocusDirection::Left,
            Some(&pane),
            None,
            100,
            30,
            &StatusBarPosition::Bottom
        ));
        assert_eq!(
            c.focus,
            ChromeFocus::Sidebar {
                sidebar: 0,
                panel: 0
            }
        );
    }

    fn full_area_pane(neighbors: crate::protocol::FocusNeighbors) -> PaneRect {
        PaneRect {
            x: 1,
            y: 1,
            width: 68,
            height: 27,
            neighbors,
        }
    }

    #[test]
    fn a_full_area_pane_with_a_server_neighbour_is_forwarded() {
        let neighbors = crate::protocol::FocusNeighbors {
            left: true,
            right: true,
            ..Default::default()
        };
        let mut c = chrome_with(SidebarEdge::Left, 30);
        assert!(!intercept_focus(
            &mut c,
            FocusDirection::Left,
            Some(&full_area_pane(neighbors)),
            None,
            100,
            30,
            &StatusBarPosition::Bottom
        ));
        assert_eq!(c.focus, ChromeFocus::Content);

        let mut c = chrome_with(SidebarEdge::Right, 30);
        assert!(!intercept_focus(
            &mut c,
            FocusDirection::Right,
            Some(&PaneRect {
                x: 0,
                ..full_area_pane(neighbors)
            }),
            None,
            100,
            30,
            &StatusBarPosition::Bottom
        ));
        assert_eq!(c.focus, ChromeFocus::Content);
    }

    #[test]
    fn the_edge_of_a_smaller_frame_enters_the_sidebar_on_that_edge() {
        // A smaller client on the session makes the server send 50x20 frames,
        // short of this client's content rect on the right and at the bottom.
        let frame = Some((50, 20));
        let right_edge = PaneRect {
            x: 26,
            y: 1,
            width: 23,
            height: 17,
            ..Default::default()
        };
        for (edge, size, dir) in [
            (SidebarEdge::Right, 30, FocusDirection::Right),
            (SidebarEdge::Bottom, 6, FocusDirection::Down),
        ] {
            let mut c = chrome_with(edge, size);
            assert!(
                !intercept_focus(
                    &mut c,
                    dir.clone(),
                    Some(&right_edge),
                    None,
                    100,
                    30,
                    &StatusBarPosition::Bottom
                ),
                "{edge:?}: measured against the pane area, the frame's edge is not an edge"
            );
            assert!(
                intercept_focus(
                    &mut c,
                    dir,
                    Some(&right_edge),
                    frame,
                    100,
                    30,
                    &StatusBarPosition::Bottom
                ),
                "{edge:?}: measured against the frame, it is"
            );
            assert!(matches!(c.focus, ChromeFocus::Sidebar { .. }), "{edge:?}");
        }
        // A pane short of the frame's right edge stays a pane move.
        let mut c = chrome_with(SidebarEdge::Right, 30);
        let inner = PaneRect {
            width: 20,
            ..right_edge
        };
        assert!(!intercept_focus(
            &mut c,
            FocusDirection::Right,
            Some(&inner),
            frame,
            100,
            30,
            &StatusBarPosition::Bottom
        ));
    }

    #[test]
    fn a_full_area_pane_with_no_neighbour_that_way_enters_the_sidebar() {
        let neighbors = crate::protocol::FocusNeighbors {
            right: true,
            ..Default::default()
        };
        let mut c = chrome_with(SidebarEdge::Left, 30);
        assert!(intercept_focus(
            &mut c,
            FocusDirection::Left,
            Some(&full_area_pane(neighbors)),
            None,
            100,
            30,
            &StatusBarPosition::Bottom
        ));
        assert_eq!(
            c.focus,
            ChromeFocus::Sidebar {
                sidebar: 0,
                panel: 0
            }
        );
    }

    #[test]
    fn moving_left_from_a_non_edge_pane_is_forwarded() {
        let mut c = chrome_with(SidebarEdge::Left, 30);
        let pane = PaneRect {
            x: 35,
            y: 0,
            width: 35,
            height: 29,
            ..Default::default()
        };
        assert!(!intercept_focus(
            &mut c,
            FocusDirection::Left,
            Some(&pane),
            None,
            100,
            30,
            &StatusBarPosition::Bottom
        ));
        assert_eq!(c.focus, ChromeFocus::Content);
    }

    #[test]
    fn moving_left_with_no_left_sidebar_is_forwarded() {
        let mut c = chrome_with(SidebarEdge::Right, 20);
        let pane = PaneRect {
            x: 0,
            y: 0,
            width: 80,
            height: 29,
            ..Default::default()
        };
        assert!(!intercept_focus(
            &mut c,
            FocusDirection::Left,
            Some(&pane),
            None,
            100,
            30,
            &StatusBarPosition::Bottom
        ));
    }

    #[test]
    fn an_unknown_pane_rect_is_always_forwarded_never_guessed() {
        let mut c = chrome_with(SidebarEdge::Left, 30);
        assert!(!intercept_focus(
            &mut c,
            FocusDirection::Left,
            None,
            None,
            100,
            30,
            &StatusBarPosition::Bottom
        ));
    }

    /// Spec assertion 14, rewritten: the original encoded a model of
    /// `status_bar_position` that turned out to be false.
    ///
    /// It asserted that under `Top` the pane area starts at y=1. The server
    /// never honours the option -- it always draws the bar on the LAST row --
    /// so that shifted the edge threshold one row down and a full-height pane
    /// stopped registering as the bottom edge. The old test still passed,
    /// because its pane (`y: 1, height: 24`) cleared BOTH thresholds; it could
    /// not discriminate, which is why the bug survived it.
    ///
    /// Rebuilt around a pane that DOES discriminate: content is 25 rows, less
    /// the status row leaves 24 usable (0..=23), so a bordered full-height pane
    /// has interior `y: 1, height: 22`. Against the old `Top` threshold of 25
    /// that is `1 + 22 + 1 = 24 >= 25` -> false, and entering the bottom sidebar
    /// from a maximised pane would have silently failed under `"top"`.
    #[test]
    fn the_bottom_edge_test_is_unaffected_by_status_bar_position() {
        // A bordered full-height pane's interior, flush to the bottom edge.
        let at_edge = PaneRect {
            x: 0,
            y: 1,
            width: 100,
            height: 22,
            ..Default::default()
        };
        for sb in [StatusBarPosition::Top, StatusBarPosition::Bottom] {
            let mut c = chrome_with(SidebarEdge::Bottom, 5);
            assert!(
                intercept_focus(
                    &mut c,
                    FocusDirection::Down,
                    Some(&at_edge),
                    None,
                    100,
                    30,
                    &sb
                ),
                "a full-height pane is at the bottom edge under {sb:?}"
            );
        }

        // The discriminating negative: a short pane is NOT at the bottom edge,
        // so the command must fall through to the server under either setting.
        let mid = PaneRect {
            x: 0,
            y: 1,
            width: 100,
            height: 10,
            ..Default::default()
        };
        for sb in [StatusBarPosition::Top, StatusBarPosition::Bottom] {
            let mut c = chrome_with(SidebarEdge::Bottom, 5);
            assert!(
                !intercept_focus(&mut c, FocusDirection::Down, Some(&mid), None, 100, 30, &sb),
                "a mid-screen pane must not be captured under {sb:?}"
            );
        }
    }

    #[test]
    fn leaving_a_left_sidebar_rightwards_returns_to_content() {
        let mut c = chrome_with(SidebarEdge::Left, 30);
        c.focus = ChromeFocus::Sidebar {
            sidebar: 0,
            panel: 0,
        };
        assert!(intercept_focus(
            &mut c,
            FocusDirection::Right,
            None,
            None,
            100,
            30,
            &StatusBarPosition::Bottom
        ));
        assert_eq!(c.focus, ChromeFocus::Content);
    }

    #[test]
    fn moving_down_inside_a_vertical_sidebar_walks_the_stack() {
        let mut c = Chrome::from_config(&[SidebarConfig {
            edge: SidebarEdge::Left,
            size: 30,
            visible: true,
            style: Default::default(),
            collapse_to_strip: false,
            panel: vec![
                PanelConfig {
                    editor: None,
                    icons: None,
                    command: None,
                    plugin: "placeholder".into(),
                    weight: 1,
                },
                PanelConfig {
                    editor: None,
                    icons: None,
                    command: None,
                    plugin: "placeholder".into(),
                    weight: 1,
                },
            ],
        }]);
        c.focus = ChromeFocus::Sidebar {
            sidebar: 0,
            panel: 0,
        };
        assert!(intercept_focus(
            &mut c,
            FocusDirection::Down,
            None,
            None,
            100,
            30,
            &StatusBarPosition::Bottom
        ));
        assert_eq!(
            c.focus,
            ChromeFocus::Sidebar {
                sidebar: 0,
                panel: 1
            }
        );
    }

    #[test]
    fn moving_past_the_last_stacked_panel_is_a_swallowed_no_op() {
        let mut c = chrome_with(SidebarEdge::Left, 30);
        c.focus = ChromeFocus::Sidebar {
            sidebar: 0,
            panel: 0,
        };
        // Swallowed (never forwarded to the server) but focus does not move.
        assert!(intercept_focus(
            &mut c,
            FocusDirection::Down,
            None,
            None,
            100,
            30,
            &StatusBarPosition::Bottom
        ));
        assert_eq!(
            c.focus,
            ChromeFocus::Sidebar {
                sidebar: 0,
                panel: 0
            }
        );
    }

    #[test]
    fn moving_further_left_inside_a_left_sidebar_is_a_swallowed_no_op() {
        let mut c = chrome_with(SidebarEdge::Left, 30);
        c.focus = ChromeFocus::Sidebar {
            sidebar: 0,
            panel: 0,
        };
        assert!(intercept_focus(
            &mut c,
            FocusDirection::Left,
            None,
            None,
            100,
            30,
            &StatusBarPosition::Bottom
        ));
        assert_eq!(
            c.focus,
            ChromeFocus::Sidebar {
                sidebar: 0,
                panel: 0
            }
        );
    }
}

#[cfg(test)]
mod resize_tests {
    use super::*;
    use crate::config::sidebar::{PanelConfig, SidebarConfig};
    use crate::server::layout::FocusDirection::{Down, Left, Right, Up};

    fn focused(edge: SidebarEdge, size: u16, weights: &[u16]) -> Chrome {
        let mut c = Chrome::from_config(&[SidebarConfig {
            edge,
            size,
            visible: true,
            style: Default::default(),
            collapse_to_strip: false,
            panel: weights
                .iter()
                .map(|w| PanelConfig {
                    editor: None,
                    icons: None,
                    command: None,
                    plugin: "placeholder".into(),
                    weight: *w,
                })
                .collect(),
        }]);
        assert!(c.focus_edge(edge, 100, 30), "the test sidebar must focus");
        c
    }

    #[test]
    fn direction_is_spatial_for_a_left_sidebar() {
        let mut c = focused(SidebarEdge::Left, 30, &[1]);
        assert!(c.resize_focused(Right, 5, 100, 30));
        assert_eq!(c.sidebars[0].size, 35, "Right must GROW a left sidebar");
        assert!(c.resize_focused(Left, 5, 100, 30));
        assert_eq!(c.sidebars[0].size, 30, "Left must SHRINK a left sidebar");
    }

    #[test]
    fn direction_is_spatial_for_a_right_sidebar() {
        // The mirror image: the same key that grows a left sidebar shrinks this
        // one. Signing the arithmetic by the command's NAME rather than by the
        // edge is exactly the bug this catches.
        let mut c = focused(SidebarEdge::Right, 30, &[1]);
        assert!(c.resize_focused(Left, 5, 100, 30));
        assert_eq!(c.sidebars[0].size, 35, "Left must GROW a right sidebar");
        assert!(c.resize_focused(Right, 5, 100, 30));
        assert_eq!(c.sidebars[0].size, 30, "Right must SHRINK a right sidebar");
    }

    #[test]
    fn direction_is_spatial_for_a_bottom_sidebar() {
        let mut c = focused(SidebarEdge::Bottom, 8, &[1]);
        assert!(c.resize_focused(Up, 2, 100, 30));
        assert_eq!(c.sidebars[0].size, 10, "Up must GROW a bottom sidebar");
        assert!(c.resize_focused(Down, 2, 100, 30));
        assert_eq!(c.sidebars[0].size, 8, "Down must SHRINK a bottom sidebar");
    }

    #[test]
    fn the_stack_axis_moves_the_focused_panels_weight() {
        let mut c = focused(SidebarEdge::Left, 30, &[1, 1]);
        assert!(c.resize_focused(Down, 5, 100, 30));
        assert_eq!(
            c.sidebars[0].panels[0].weight, 2,
            "Down must grow the focused panel, as it grows a focused pane"
        );
        assert_eq!(
            c.sidebars[0].size, 30,
            "the stack axis must not move `size`"
        );
        assert!(c.resize_focused(Up, 5, 100, 30));
        assert_eq!(c.sidebars[0].panels[0].weight, 1);
    }

    #[test]
    fn a_bottom_sidebars_stack_axis_is_horizontal() {
        let mut c = focused(SidebarEdge::Bottom, 8, &[1, 1]);
        assert!(c.resize_focused(Right, 5, 100, 30));
        assert_eq!(c.sidebars[0].panels[0].weight, 2);
        assert_eq!(c.sidebars[0].size, 8);
    }

    #[test]
    fn a_weight_never_falls_below_one() {
        let mut c = focused(SidebarEdge::Left, 30, &[1, 1]);
        assert!(!c.resize_focused(Up, 5, 100, 30), "nothing to shrink");
        assert_eq!(c.sidebars[0].panels[0].weight, 1);
    }

    #[test]
    fn a_weight_change_that_would_drop_a_panel_is_refused() {
        // The placeholder needs 2 rows. In a 30-row sidebar a 14:1 split still
        // leaves the second panel 2 rows; 15:1 does not, and dropping it is
        // exactly what the user did not ask for.
        let mut c = focused(SidebarEdge::Left, 30, &[1, 1]);
        let mut last = 1;
        for _ in 0..40 {
            if !c.resize_focused(Down, 5, 100, 30) {
                break;
            }
            last = c.sidebars[0].panels[0].weight;
        }
        assert!(last > 1, "the weight never grew at all");
        assert_eq!(
            c.panel_rects(100, 30).len(),
            2,
            "growing one panel dropped its neighbour off the screen"
        );
    }

    #[test]
    fn a_size_never_shrinks_below_what_the_panels_need() {
        // The placeholder's `min_size` is 8 columns; below that `split_panels`
        // drops it and the sidebar paints nothing at all.
        //
        // The floor was 8 before frames. It is now 10: the zellij box takes a
        // column on each side of the interior, so a sidebar shrunk to 8 would
        // hand the placeholder 6 columns -- two fewer than it asked for. The
        // PAINTED width is still exactly 8, which is what the floor is for.
        let mut c = focused(SidebarEdge::Left, 30, &[1]);
        for _ in 0..20 {
            c.resize_focused(Left, 5, 100, 30);
        }
        assert_eq!(c.sidebars[0].size, 8 + 2);
        // Asserting the panel is still LAID OUT would be vacuous: `split_panels`
        // drops on the stack axis, which a vertical sidebar's width does not
        // touch, and it never drops the last panel anyway. What the floor
        // actually buys is the painted WIDTH.
        let rects = c.panel_rects(100, 30);
        assert_eq!(rects.len(), 1);
        assert_eq!(rects[0].2.width, 8, "the panel is painted at the floor");
    }

    /// The tmux seam takes one column, not two, so the same sidebar's floor is
    /// one lower -- and the painted width is still the plugin's minimum.
    #[test]
    fn the_size_floor_follows_the_style_the_frame_is_drawn_in() {
        let mut c = focused(SidebarEdge::Left, 30, &[1]);
        c.set_border_style(BorderStyle::TmuxStyle);
        for _ in 0..20 {
            c.resize_focused(Left, 5, 100, 30);
        }
        assert_eq!(c.sidebars[0].size, 8 + 1);
        let rects = c.panel_rects(100, 30);
        assert_eq!(rects[0].2.width, 8, "the panel is painted at the floor");
    }

    #[test]
    fn a_size_never_grows_past_what_the_terminal_can_give() {
        // `MIN_CONTENT_COLS` is 20, so at 100 columns the sidebar stops at 80.
        let mut c = focused(SidebarEdge::Left, 30, &[1]);
        for _ in 0..40 {
            c.resize_focused(Right, 5, 100, 30);
        }
        assert_eq!(c.sidebars[0].size, 80);
        assert!(
            c.content_rect(100, 30).width >= 20,
            "the content rect lost its minimum"
        );
        // And the stored value must not have run ahead of what was granted: a
        // later, smaller terminal would silently force-hide the sidebar.
        assert!(c.has_any_visible(100, 30));
    }

    #[test]
    fn the_arithmetic_starts_from_the_granted_size_not_the_stored_one() {
        // Stored 60 but only 40 granted at this width. One shrink must move the
        // edge the user can actually see, not walk the stored number down to a
        // value that changes nothing on screen.
        let mut c = focused(SidebarEdge::Left, 60, &[1]);
        assert_eq!(effective_sizes(&c.geoms(), 60, 30)[0], 40);
        assert!(c.resize_focused(Left, 5, 60, 30));
        assert_eq!(c.sidebars[0].size, 35);
    }

    /// Two sidebars, focus on the first. The single-sidebar helper cannot see
    /// any of the cross-sidebar cases -- `effective_sizes` only starts sharing
    /// a budget when there is something to share it with.
    fn focused_two(a: SidebarConfig, b: SidebarConfig) -> Chrome {
        let edge = a.edge;
        let mut c = Chrome::from_config(&[a, b]);
        assert!(c.focus_edge(edge, 100, 30), "the test sidebar must focus");
        c
    }

    fn bar(edge: SidebarEdge, size: u16, panels: usize) -> SidebarConfig {
        SidebarConfig {
            edge,
            size,
            visible: true,
            style: Default::default(),
            collapse_to_strip: false,
            panel: (0..panels)
                .map(|_| PanelConfig {
                    editor: None,
                    icons: None,
                    command: None,
                    plugin: "placeholder".into(),
                    weight: 1,
                })
                .collect(),
        }
    }

    // -- refocus_edge -------------------------------------------------------

    fn weighted(edge: SidebarEdge, size: u16, weights: &[u16]) -> SidebarConfig {
        SidebarConfig {
            edge,
            size,
            visible: true,
            style: Default::default(),
            collapse_to_strip: false,
            panel: weights
                .iter()
                .map(|w| PanelConfig {
                    editor: None,
                    icons: None,
                    command: None,
                    plugin: "placeholder".into(),
                    weight: *w,
                })
                .collect(),
        }
    }

    #[test]
    fn refocus_edge_falls_back_when_the_target_panel_is_not_laid_out() {
        // The regression this exists for. A 100:1 split over 30 rows gives the
        // second panel a share below the placeholder's `min_rows`, so
        // `split_panels` DROPS it -- while `panels.len()` is still 2. Clamping
        // on the count would restore focus to a panel that is never painted.
        let mut c = Chrome::from_config(&[weighted(SidebarEdge::Left, 30, &[100, 1])]);
        let laid_out: Vec<usize> = c
            .panel_rects(100, 30)
            .into_iter()
            .map(|(_, p, _)| p)
            .collect();
        assert_eq!(laid_out, vec![0], "the fixture did not drop a panel");

        assert!(c.refocus_edge(SidebarEdge::Left, 1, 100, 30));
        assert_eq!(
            c.focus,
            ChromeFocus::Sidebar {
                sidebar: 0,
                panel: 0
            },
            "focus landed on a panel that is not painted"
        );
        assert_eq!(c.sidebars[0].focused_panel, 0);
    }

    #[test]
    fn refocus_edge_restores_the_exact_panel_when_it_is_still_laid_out() {
        let mut c = Chrome::from_config(&[weighted(SidebarEdge::Left, 30, &[1, 1])]);
        assert!(c.refocus_edge(SidebarEdge::Left, 1, 100, 30));
        assert_eq!(
            c.focus,
            ChromeFocus::Sidebar {
                sidebar: 0,
                panel: 1
            }
        );
    }

    #[test]
    fn refocus_edge_refuses_a_hidden_sidebar_without_opening_it() {
        // The one behavioural difference from `focus_edge`: this restores focus
        // the user already had, so a config that just hid the sidebar must win.
        let mut c = Chrome::from_config(&[weighted(SidebarEdge::Left, 30, &[1])]);
        c.sidebars[0].visible = false;
        assert!(!c.refocus_edge(SidebarEdge::Left, 0, 100, 30));
        assert!(!c.sidebars[0].visible, "refocus_edge opened the sidebar");
        assert_eq!(c.focus, ChromeFocus::Content);
    }

    #[test]
    fn refocus_edge_refuses_an_edge_the_config_no_longer_declares() {
        let mut c = Chrome::from_config(&[weighted(SidebarEdge::Left, 30, &[1])]);
        assert!(!c.refocus_edge(SidebarEdge::Right, 0, 100, 30));
        assert_eq!(c.focus, ChromeFocus::Content);
    }

    #[test]
    fn growing_one_sidebar_never_force_hides_another() {
        // 100 columns, `MIN_CONTENT_COLS` 20: the verticals share an 80-column
        // budget in declaration order, so a left sidebar grown to 80 leaves the
        // right one a budget of zero and it disappears -- while the left's own
        // granted size is a perfectly healthy 80.
        let mut c = focused_two(
            bar(SidebarEdge::Left, 30, 1),
            bar(SidebarEdge::Right, 40, 1),
        );
        for _ in 0..40 {
            c.resize_focused(Right, 5, 100, 30);
        }
        let bars: Vec<usize> = c
            .panel_rects(100, 30)
            .into_iter()
            .map(|(s, _, _)| s)
            .collect();
        assert!(
            bars.contains(&1),
            "growing the left sidebar force-hid the right one (left is now {})",
            c.sidebars[0].size
        );
        assert_eq!(
            c.sidebars[0].size, 75,
            "the left sidebar should stop one step short of erasing its neighbour"
        );
    }

    #[test]
    fn growing_a_vertical_never_drops_the_bottom_sidebars_panels() {
        // The second face of the same hole: a vertical's width is subtracted
        // from `content.width`, which IS the bottom sidebar's bar, and ITS
        // panels are dropped on `min_cols` (8 for the placeholder). Three
        // panels need 24 columns between them.
        let mut c = focused_two(
            bar(SidebarEdge::Left, 30, 1),
            bar(SidebarEdge::Bottom, 6, 3),
        );
        let bottom_panels = |c: &Chrome| {
            c.panel_rects(100, 30)
                .into_iter()
                .filter(|(s, _, _)| *s == 1)
                .count()
        };
        assert_eq!(bottom_panels(&c), 3, "all three must start laid out");
        for _ in 0..40 {
            c.resize_focused(Right, 5, 100, 30);
        }
        assert_eq!(
            bottom_panels(&c),
            3,
            "growing the left sidebar dropped a panel out of the bottom one \
             (left is now {})",
            c.sidebars[0].size
        );
    }

    #[test]
    fn a_resize_that_rescues_a_dropped_panel_is_allowed() {
        // The vanish check must be a SUBSET test, not equality. A config can
        // arrive with a sidebar already force-hidden (or a panel already
        // dropped), and shrinking back is exactly how the user recovers it --
        // under an equality test the recovering press would be refused for
        // changing the laid-out set, trapping them.
        let mut c = focused_two(
            bar(SidebarEdge::Left, 80, 1),
            bar(SidebarEdge::Right, 40, 1),
        );
        let bars = |c: &Chrome| -> Vec<usize> {
            c.panel_rects(100, 30)
                .into_iter()
                .map(|(s, _, _)| s)
                .collect()
        };
        assert!(
            !bars(&c).contains(&1),
            "the right sidebar starts force-hidden"
        );
        assert!(
            c.resize_focused(Left, 5, 100, 30),
            "the shrink must be allowed"
        );
        assert_eq!(c.sidebars[0].size, 75);
        assert!(
            bars(&c).contains(&1),
            "shrinking did not bring the right sidebar back"
        );
    }

    #[test]
    fn a_grow_takes_a_partial_grant_rather_than_stalling() {
        // 100 columns, ceiling 80, stored 78: the step of 5 does not divide the
        // 2 columns left, so the press asks for 83 and the layout gives 80.
        // That is a real move and must be taken -- refusing it wedges the
        // sidebar at 78 for good, since every later press asks the same
        // question and gets the same answer.
        let mut c = focused(SidebarEdge::Left, 78, &[1]);
        assert!(
            c.resize_focused(Right, 5, 100, 30),
            "the partial grant was refused"
        );
        assert_eq!(c.sidebars[0].size, 80);
        // And THEN it is genuinely stuck, which is the no-op case.
        assert!(!c.resize_focused(Right, 5, 100, 30));
        assert_eq!(c.sidebars[0].size, 80);
    }

    #[test]
    fn a_grow_the_terminal_cannot_honour_keeps_the_remembered_size() {
        // Stored 60, granted 40 at a 60-column terminal. The press cannot move
        // anything on screen, so it must not rewrite 60 down to 40 either --
        // the user chose that width at a bigger terminal and will want it back.
        let mut c = focused(SidebarEdge::Left, 60, &[1]);
        assert_eq!(effective_sizes(&c.geoms(), 60, 30)[0], 40);
        assert!(!c.resize_focused(Right, 5, 60, 30));
        assert_eq!(c.sidebars[0].size, 60, "a clamped grow discarded the size");
    }

    #[test]
    fn with_focus_on_the_content_nothing_is_consumed() {
        // The regression gate: this is every client without a sidebar, and
        // every client whose sidebar is not focused.
        let mut c = focused(SidebarEdge::Left, 30, &[1]);
        c.leave_sidebar();
        assert!(!intercept_resize(&mut c, Right, 5, 100, 30));
        assert_eq!(c.sidebars[0].size, 30);

        let mut empty = Chrome::from_config(&[]);
        assert!(!intercept_resize(&mut empty, Right, 5, 100, 30));
    }

    #[test]
    fn a_clamped_resize_is_still_consumed() {
        // Nothing inside a sidebar reaches the server -- a resize with nowhere
        // to go is a swallowed no-op, never a leaked pane resize.
        let mut c = focused(SidebarEdge::Left, 30, &[1]);
        for _ in 0..20 {
            c.resize_focused(Left, 5, 100, 30);
        }
        assert!(!c.resize_focused(Left, 5, 100, 30), "already at the floor");
        assert!(
            intercept_resize(&mut c, Left, 5, 100, 30),
            "a clamped resize must still be consumed"
        );
    }

    #[test]
    fn focus_stranded_by_a_resize_is_released_rather_than_consumed() {
        // A SIGWINCH between the prefix and the chord key can force-hide the
        // sidebar while `chrome.focus` still names it. The command must reach
        // the server, not vanish into a panel nobody can see.
        let mut c = focused(SidebarEdge::Left, 30, &[1]);
        assert!(!intercept_resize(&mut c, Right, 5, 20, 30));
        assert_eq!(c.focus, ChromeFocus::Content);
    }

    fn flat(mut cfg: SidebarConfig) -> SidebarConfig {
        cfg.style = SidebarStyle::Flat;
        cfg
    }

    #[test]
    fn a_flat_sidebars_divider_belongs_to_no_panel_and_its_panels_start_at_the_edge() {
        let c = Chrome::from_config(&[flat(bar(SidebarEdge::Left, 30, 1))]);
        let rects = c.panel_rects(100, 30);
        assert_eq!(rects.len(), 1);
        let r = rects[0].2;
        assert_eq!((r.x, r.y, r.width), (0, 0, 29));
        // The divider column is inside the sidebar and inside no panel, so a
        // click on it is swallowed instead of reaching a pane.
        assert_eq!(c.sidebar_at(100, 30, 29, 5), Some(0));
        assert!(!rects
            .iter()
            .any(|(_, _, r)| 29 >= r.x && 29 < r.x + r.width));
        // The boxed default still insets by the frame.
        let boxed = Chrome::from_config(&[bar(SidebarEdge::Left, 30, 1)]);
        assert_eq!(boxed.panel_rects(100, 30)[0].2.x, 1);
    }

    #[test]
    fn a_panel_built_from_config_draws_the_shared_header() {
        let theme = CompositorTheme::default();
        let mut cfg = bar(SidebarEdge::Left, 30, 1);
        cfg.panel[0].plugin = "agents".into();
        let c = Chrome::from_config(&[cfg]);
        let grid = c.sidebars[0].panels[0]
            .plugin
            .render(28, 6, PanelFocus::Inactive, &theme);
        let header: String = grid[0].iter().map(|cell| cell.c).collect();
        assert_eq!(header.trim_end(), " agents");
    }

    fn strippable(edge: SidebarEdge) -> SidebarConfig {
        SidebarConfig {
            collapse_to_strip: true,
            ..bar(edge, 30, 1)
        }
    }

    /// The state a toggle leaves behind, as what the client persists and what
    /// the server is told.
    fn observable(c: &Chrome) -> (crate::client::sidebar_state::SidebarState, Rect) {
        (
            crate::client::sidebar_state::SidebarState::from_chrome(c),
            c.content_rect(100, 30),
        )
    }

    #[test]
    fn the_button_and_the_keyboard_collapse_to_the_same_state() {
        let mut by_mouse = Chrome::from_config(&[strippable(SidebarEdge::Left)]);
        let mut by_key = Chrome::from_config(&[strippable(SidebarEdge::Left)]);
        let bar = by_mouse.bar_rects(100, 30)[0].1;
        let b = collapse_button(
            by_mouse.sidebars[0].style,
            &by_mouse.border_style,
            SidebarEdge::Left,
            bar,
        )
        .expect("an expanded sidebar has a button");
        let (si, hit) = by_mouse.bar_hit(100, 30, b.x, b.y).expect("on the bar");
        assert_eq!(hit, BarHit::Button);
        by_mouse.toggle_edge(by_mouse.sidebars[si].edge);
        by_key.toggle_edge(SidebarEdge::Left);
        assert_eq!(observable(&by_mouse), observable(&by_key));
        // Collapsed: a strip, with the panes given the rest.
        assert_eq!(by_mouse.content_rect(100, 30).x, 1);
        assert!(by_mouse.panel_rects(100, 30).is_empty());

        // Any cell of the strip expands it again, by either route.
        let (si, hit) = by_mouse.bar_hit(100, 30, 0, 3).expect("the strip");
        assert_eq!(hit, BarHit::Strip);
        by_mouse.toggle_edge(by_mouse.sidebars[si].edge);
        by_key.toggle_edge(SidebarEdge::Left);
        assert_eq!(observable(&by_mouse), observable(&by_key));
        assert_eq!(by_mouse.content_rect(100, 30).x, 30);
    }

    #[test]
    fn collapsing_the_focused_sidebar_returns_the_keyboard_to_the_content() {
        let mut c = Chrome::from_config(&[strippable(SidebarEdge::Left)]);
        assert!(c.focus_edge(SidebarEdge::Left, 100, 30));
        c.toggle_edge(SidebarEdge::Left);
        assert_eq!(c.focus, ChromeFocus::Content);
        assert_eq!(c.focused_panel(100, 30), None);
    }

    #[test]
    fn a_strip_takes_no_focus_until_focus_edge_expands_it() {
        let mut c = Chrome::from_config(&[strippable(SidebarEdge::Left)]);
        c.toggle_edge(SidebarEdge::Left);
        assert_eq!(c.sidebar_on(SidebarEdge::Left, 100, 30), None);
        assert!(c.focus_edge(SidebarEdge::Left, 100, 30));
        assert!(c.sidebars[0].visible, "focusing a strip expands it");
        assert_eq!(c.sidebar_on(SidebarEdge::Left, 100, 30), Some(0));
    }

    #[test]
    fn without_collapse_to_strip_the_button_hides_the_sidebar_fully() {
        let mut c = Chrome::from_config(&[bar(SidebarEdge::Left, 30, 1)]);
        let bar_rect = c.bar_rects(100, 30)[0].1;
        let b = collapse_button(
            c.sidebars[0].style,
            &c.border_style,
            SidebarEdge::Left,
            bar_rect,
        )
        .expect("the button is shown either way");
        assert_eq!(
            c.bar_hit(100, 30, b.x, b.y).map(|(_, h)| h),
            Some(BarHit::Button)
        );
        c.toggle_edge(SidebarEdge::Left);
        assert!(c.bar_rects(100, 30).is_empty());
        assert_eq!(c.content_rect(100, 30).x, 0);
        assert_eq!(c.bar_hit(100, 30, 0, 3), None);
    }

    #[test]
    fn a_sidebar_configured_hidden_starts_as_a_strip() {
        let mut cfg = strippable(SidebarEdge::Right);
        cfg.visible = false;
        let c = Chrome::from_config(&[cfg]);
        assert_eq!(c.bar_rects(100, 30)[0].1.width, 1);
        assert_eq!(
            c.bar_hit(100, 30, 99, 4).map(|(_, h)| h),
            Some(BarHit::Strip)
        );
    }

    #[test]
    fn a_collapsed_sidebar_comes_back_as_a_strip_after_a_restart() {
        use crate::client::sidebar_state::{apply, load_from, save_to, SidebarState};
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("sidebar.json");
        let mut c = Chrome::from_config(&[strippable(SidebarEdge::Left)]);
        c.toggle_edge(SidebarEdge::Left);
        save_to(&path, &SidebarState::from_chrome(&c));

        let mut fresh = Chrome::from_config(&[strippable(SidebarEdge::Left)]);
        assert_eq!(fresh.bar_rects(100, 30)[0].1.width, 30);
        apply(&mut fresh, &load_from(&path));
        assert_eq!(fresh.bar_rects(100, 30)[0].1.width, 1);
        // A state file written before this key existed has the same shape.
        let old = SidebarState::from_json(
            r#"{"bars":[{"edge":"left","visible":false,"size":30,"weights":[1]}]}"#,
        );
        let mut legacy = Chrome::from_config(&[strippable(SidebarEdge::Left)]);
        apply(&mut legacy, &old);
        assert_eq!(legacy.bar_rects(100, 30)[0].1.width, 1);
    }

    #[test]
    fn the_chip_cells_route_to_the_button_and_their_neighbour_to_the_panel() {
        let (tc, tr) = (100, 40);
        for style in [SidebarStyle::Boxed, SidebarStyle::Flat] {
            for edge in [SidebarEdge::Left, SidebarEdge::Right, SidebarEdge::Bottom] {
                let size = if edge == SidebarEdge::Bottom { 8 } else { 30 };
                let mut cfg = bar(edge, size, 1);
                cfg.style = style;
                let c = Chrome::from_config(&[cfg]);
                let bar_rect = c.bar_rects(tc, tr)[0].1;
                let chip = collapse_button(style, &c.border_style, edge, bar_rect).expect("a chip");
                assert_eq!(chip.width, 3, "{style:?} {edge:?}");
                // The chip lies inside the panel's rect: only the routing order
                // keeps the click from the panel.
                let panel = c.panel_rects(tc, tr)[0].2;
                assert!(chip.x >= panel.x && chip.x + chip.width <= panel.x + panel.width);
                for dx in 0..chip.width {
                    assert_eq!(
                        c.pointer_target(tc, tr, chip.x + dx, chip.y),
                        PointerTarget::Button(0),
                        "{style:?} {edge:?} chip cell {dx}"
                    );
                }
                let beside = if edge == SidebarEdge::Right {
                    chip.x + chip.width
                } else {
                    chip.x - 1
                };
                assert_eq!(
                    c.pointer_target(tc, tr, beside, chip.y),
                    PointerTarget::Panel {
                        sidebar: 0,
                        panel: 0
                    },
                    "{style:?} {edge:?} next to the chip"
                );
            }
        }
    }

    #[test]
    fn every_strip_cell_routes_to_expand_and_content_stays_content() {
        let (tc, tr) = (100, 40);
        let mut cfg = strippable(SidebarEdge::Left);
        cfg.visible = false;
        let c = Chrome::from_config(&[cfg]);
        let strip = c.bar_rects(tc, tr)[0].1;
        for y in strip.y..strip.y + strip.height {
            assert_eq!(
                c.pointer_target(tc, tr, strip.x, y),
                PointerTarget::Strip(0)
            );
        }
        assert_eq!(c.pointer_target(tc, tr, 5, 5), PointerTarget::Content);
    }

    #[test]
    fn the_frame_belongs_to_no_panel() {
        let (tc, tr) = (100, 40);
        let mut cfg = bar(SidebarEdge::Left, 30, 1);
        cfg.style = SidebarStyle::Flat;
        let c = Chrome::from_config(&[cfg]);
        assert_eq!(c.pointer_target(tc, tr, 29, 3), PointerTarget::Frame(0));
    }

    #[test]
    fn only_a_chip_or_a_strip_collapses_on_a_press() {
        let (tc, tr) = (100, 40);
        let mut cfg = strippable(SidebarEdge::Left);
        cfg.style = SidebarStyle::Flat;
        let mut c = Chrome::from_config(&[cfg]);
        let bar_rect = c.bar_rects(tc, tr)[0].1;
        let chip = collapse_button(
            SidebarStyle::Flat,
            &c.border_style,
            SidebarEdge::Left,
            bar_rect,
        )
        .unwrap();
        assert_eq!(
            c.collapse_press(tc, tr, chip.x + 1, chip.y),
            Some(SidebarEdge::Left)
        );
        assert_eq!(
            c.collapse_press(tc, tr, chip.x - 1, chip.y),
            None,
            "a panel cell"
        );
        assert_eq!(
            c.collapse_press(tc, tr, bar_rect.width - 1, 2),
            None,
            "the divider"
        );
        assert_eq!(c.collapse_press(tc, tr, 60, 5), None, "content");
        c.toggle_edge(SidebarEdge::Left);
        assert_eq!(
            c.collapse_press(tc, tr, 0, 7),
            Some(SidebarEdge::Left),
            "the strip"
        );
    }
}

#[cfg(test)]
mod drag_tests {
    use super::*;
    use crate::config::sidebar::{PanelConfig, SidebarConfig};
    use crate::server::layout::FocusDirection::{Down, Up};

    fn bar(edge: SidebarEdge, size: u16, weights: &[u16]) -> SidebarConfig {
        SidebarConfig {
            edge,
            size,
            visible: true,
            style: Default::default(),
            collapse_to_strip: false,
            panel: weights
                .iter()
                .map(|w| PanelConfig {
                    editor: None,
                    icons: None,
                    command: None,
                    plugin: "placeholder".into(),
                    weight: *w,
                })
                .collect(),
        }
    }

    fn rects_of(c: &Chrome, sidebar: usize) -> Vec<(usize, Rect)> {
        c.sidebar_panel_rects(sidebar, 100, 30)
    }

    fn weights(c: &Chrome, sidebar: usize) -> Vec<u16> {
        c.sidebars[sidebar]
            .panels
            .iter()
            .map(|p| p.weight)
            .collect()
    }

    #[test]
    fn set_sidebar_size_grants_and_stores_the_granted_value() {
        let mut c = Chrome::from_config(&[bar(SidebarEdge::Left, 30, &[1])]);
        assert!(c.set_sidebar_size(0, 40, 100, 30));
        assert_eq!(c.sidebars[0].size, 40);
        assert_eq!(c.content_rect(100, 30).width, 60);
        assert!(c.set_sidebar_size(0, 200, 100, 30));
        assert_eq!(
            c.sidebars[0].size, 80,
            "the layout grants 80, and 80 is stored"
        );
        assert!(!c.set_sidebar_size(0, 200, 100, 30), "no move is no change");
    }

    #[test]
    fn set_sidebar_size_clamps_to_the_minimum() {
        let mut c = Chrome::from_config(&[bar(SidebarEdge::Left, 30, &[1])]);
        let min = c.min_size(0);
        assert!(min > 1);
        assert!(c.set_sidebar_size(0, 1, 100, 30));
        assert_eq!(c.sidebars[0].size, min);
        assert_eq!(c.panel_rects(100, 30).len(), 1);
    }

    #[test]
    fn set_sidebar_size_refuses_a_size_that_drops_a_panel() {
        let mut c = Chrome::from_config(&[
            bar(SidebarEdge::Left, 30, &[1]),
            bar(SidebarEdge::Bottom, 8, &[1, 1, 1]),
        ]);
        assert_eq!(c.panel_rects(100, 30).len(), 4);
        assert!(c.set_sidebar_size(0, 70, 100, 30));
        assert_eq!(c.panel_rects(100, 30).len(), 4);
        assert!(!c.set_sidebar_size(0, 75, 100, 30));
        assert_eq!(c.sidebars[0].size, 70, "a refusal keeps the last good size");
        assert_eq!(c.panel_rects(100, 30).len(), 4);
    }

    #[test]
    fn an_edge_drag_sizes_the_sidebar_from_the_pointer() {
        let mut c = Chrome::from_config(&[bar(SidebarEdge::Left, 30, &[1])]);
        assert!(c.drag_edge_to(0, 39, 3, 100, 30));
        assert_eq!(c.sidebars[0].size, 40);
        assert_eq!(
            c.drag_handle(100, 30, 39, 3),
            Some(DragHandle::Edge { sidebar: 0 })
        );

        let mut c = Chrome::from_config(&[bar(SidebarEdge::Right, 20, &[1])]);
        assert!(c.drag_edge_to(0, 70, 3, 100, 30));
        assert_eq!(c.sidebars[0].size, 30);
        assert_eq!(
            c.drag_handle(100, 30, 70, 3),
            Some(DragHandle::Edge { sidebar: 0 })
        );

        let mut c = Chrome::from_config(&[bar(SidebarEdge::Bottom, 8, &[1])]);
        assert!(c.drag_edge_to(0, 50, 15, 100, 30));
        assert_eq!(c.sidebars[0].size, 14);
        assert_eq!(
            c.drag_handle(100, 30, 50, 15),
            Some(DragHandle::Edge { sidebar: 0 })
        );
    }

    #[test]
    fn an_edge_drag_that_would_drop_a_panel_stops_at_the_last_good_size() {
        let mut c = Chrome::from_config(&[
            bar(SidebarEdge::Left, 30, &[1]),
            bar(SidebarEdge::Bottom, 8, &[1, 1, 1]),
        ]);
        for x in 30..140 {
            c.drag_edge_to(0, x, 5, 140, 40);
        }
        assert_eq!(c.sidebars[0].size, 112);
        assert_eq!(c.panel_rects(140, 40).len(), 4);
    }

    #[test]
    fn one_long_edge_motion_stops_at_the_last_size_that_keeps_every_panel() {
        let mut c = Chrome::from_config(&[
            bar(SidebarEdge::Left, 30, &[1]),
            bar(SidebarEdge::Bottom, 8, &[1, 1, 1]),
        ]);
        assert!(c.drag_edge_to(0, 139, 5, 140, 40));
        assert_eq!(c.sidebars[0].size, 112);
        assert_eq!(c.panel_rects(140, 40).len(), 4);
    }

    #[test]
    fn an_edge_drag_stops_before_it_would_force_hide_another_sidebar() {
        let mut c = Chrome::from_config(&[
            bar(SidebarEdge::Left, 30, &[1]),
            bar(SidebarEdge::Right, 20, &[1]),
        ]);
        assert!(c.drag_edge_to(0, 99, 3, 100, 30));
        assert_eq!(c.sidebars[0].size, 60);
        assert_eq!(effective_sizes(&c.geoms(), 100, 30), vec![60, 20]);
    }

    #[test]
    fn rescaling_weights_to_cells_moves_nothing() {
        for ws in [&[1u16, 1][..], &[1, 2, 1], &[3, 1]] {
            let mut c = Chrome::from_config(&[bar(SidebarEdge::Left, 30, ws)]);
            let before = c.panel_rects(100, 30);
            let old = c.rescale_weights_to_cells(0, 100, 30).expect("rescaled");
            assert_eq!(old, ws.to_vec());
            assert_eq!(c.panel_rects(100, 30), before, "{ws:?}");
            let cells: Vec<u16> = before.iter().map(|(_, _, r)| r.height).collect();
            assert_eq!(weights(&c, 0), cells, "{ws:?}");
        }
    }

    #[test]
    fn rescaling_keeps_a_dropped_panel_dropped() {
        let mut c = Chrome::from_config(&[bar(SidebarEdge::Left, 30, &[20, 1, 20])]);
        let before = c.panel_rects(100, 30);
        assert_eq!(
            before.iter().map(|(_, p, _)| *p).collect::<Vec<_>>(),
            vec![0, 2]
        );
        assert!(c.rescale_weights_to_cells(0, 100, 30).is_some());
        assert_eq!(c.panel_rects(100, 30), before);
        assert!(c.sidebars[0].panels[1].weight >= 1);
    }

    #[test]
    fn a_single_laid_out_panel_is_not_rescaled() {
        let mut c = Chrome::from_config(&[bar(SidebarEdge::Left, 30, &[1])]);
        assert_eq!(c.rescale_weights_to_cells(0, 100, 30), None);
        assert_eq!(weights(&c, 0), vec![1]);
    }

    #[test]
    fn a_rule_drag_moves_only_the_shared_boundary() {
        let mut c = Chrome::from_config(&[bar(SidebarEdge::Left, 30, &[1, 1, 1])]);
        c.rescale_weights_to_cells(0, 100, 30).expect("rescaled");
        let before = rects_of(&c, 0);
        let rule_y = before[0].1.y + before[0].1.height;
        assert_eq!(
            c.drag_handle(100, 30, 5, rule_y),
            Some(DragHandle::Rule {
                sidebar: 0,
                before: 0,
                after: 1
            })
        );
        assert!(c.drag_rule_to(0, 0, 1, 5, rule_y + 2, 100, 30));
        let after = rects_of(&c, 0);
        assert_eq!(after[0].1.height, before[0].1.height + 2);
        assert_eq!(after[1].1.y, before[1].1.y + 2);
        assert_eq!(after[1].1.height, before[1].1.height - 2);
        assert_eq!(after[2], before[2], "a third panel does not move");
        assert_eq!(c.sidebars[0].size, 30);
        assert_eq!(
            c.drag_handle(100, 30, 5, rule_y + 2),
            Some(DragHandle::Rule {
                sidebar: 0,
                before: 0,
                after: 1
            }),
            "the rule is under the pointer"
        );
    }

    #[test]
    fn a_rule_drag_past_a_minimum_stops_at_it() {
        let mut c = Chrome::from_config(&[bar(SidebarEdge::Left, 30, &[1, 1])]);
        c.rescale_weights_to_cells(0, 100, 30).expect("rescaled");
        assert!(c.drag_rule_to(0, 0, 1, 5, 200, 100, 30));
        let after = rects_of(&c, 0);
        assert_eq!(after.len(), 2);
        assert_eq!(after[1].1.height, 2, "the placeholder's minimum");
        assert!(c.drag_rule_to(0, 0, 1, 5, 0, 100, 30));
        let after = rects_of(&c, 0);
        assert_eq!(after.len(), 2);
        assert_eq!(after[0].1.height, 2);
    }

    #[test]
    fn a_split_that_drops_a_panel_is_refused() {
        let mut c = Chrome::from_config(&[bar(SidebarEdge::Left, 30, &[1, 1])]);
        c.rescale_weights_to_cells(0, 100, 30).expect("rescaled");
        let w = weights(&c, 0);
        let span = w[0] + w[1];
        assert!(!c.set_panel_split(0, 0, 1, span - 1, 1, 100, 30));
        assert_eq!(weights(&c, 0), w);
        assert_eq!(rects_of(&c, 0).len(), 2);
    }

    fn rule_rows(c: &Chrome) -> Vec<u16> {
        rects_of(c, 0).iter().map(|(_, r)| r.y).collect()
    }

    #[test]
    fn after_a_rule_drag_both_keys_move_the_rule_by_their_amount() {
        for focus in [0usize, 1] {
            let mut c = Chrome::from_config(&[bar(SidebarEdge::Left, 30, &[1, 1])]);
            c.rescale_weights_to_cells(0, 100, 30).expect("rescaled");
            let rule = rects_of(&c, 0)[0].1.y + rects_of(&c, 0)[0].1.height;
            assert!(c.drag_rule_to(0, 0, 1, 5, rule + 1, 100, 30));
            c.focus = ChromeFocus::Sidebar {
                sidebar: 0,
                panel: focus,
            };
            let start = rule_rows(&c)[1];
            assert!(c.resize_focused(Down, 1, 100, 30), "focus {focus}");
            let down = rule_rows(&c)[1];
            assert!(c.resize_focused(Up, 1, 100, 30), "focus {focus}");
            let up = rule_rows(&c)[1];
            // Down grows the upper panel and shrinks the lower one, so it
            // moves the rule down when the upper is focused and up when the
            // lower is; Up undoes it either way.
            let expect = if focus == 0 { start + 1 } else { start - 1 };
            assert_eq!(down, expect, "focus {focus}");
            assert_eq!(up, start, "focus {focus}");
            assert!(c.resize_focused(Down, 5, 100, 30));
            assert_eq!(
                rule_rows(&c)[1],
                if focus == 0 { start + 5 } else { start - 5 }
            );
            assert_eq!(rects_of(&c, 0).len(), 2);
        }
    }

    #[test]
    fn a_sidebar_never_dragged_keeps_the_one_unit_weight_step() {
        let mut c = Chrome::from_config(&[bar(SidebarEdge::Left, 30, &[100, 100])]);
        c.focus = ChromeFocus::Sidebar {
            sidebar: 0,
            panel: 0,
        };
        let before = c.panel_rects(100, 30);
        assert!(c.resize_focused(Down, 5, 100, 30));
        assert_eq!(weights(&c, 0), vec![101, 100]);
        assert_eq!(
            c.panel_rects(100, 30),
            before,
            "one unit of 201 is absorbed"
        );
        assert!(c.resize_focused(Up, 5, 100, 30));
        assert_eq!(weights(&c, 0), vec![100, 100]);
    }

    #[test]
    fn a_key_at_a_minimum_moves_nothing_and_says_so() {
        let mut c = Chrome::from_config(&[bar(SidebarEdge::Left, 30, &[1, 1])]);
        c.rescale_weights_to_cells(0, 100, 30).expect("rescaled");
        assert!(c.drag_rule_to(0, 0, 1, 5, 200, 100, 30));
        c.focus = ChromeFocus::Sidebar {
            sidebar: 0,
            panel: 0,
        };
        let before = rects_of(&c, 0);
        assert!(!c.resize_focused(Down, 1, 100, 30));
        assert_eq!(rects_of(&c, 0), before);
    }
}
