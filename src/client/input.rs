use std::collections::{HashMap, HashSet};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::client::chrome::SidebarEdge;
use crate::client::command_palette::CommandPaletteState;
use crate::client::registry::ConnId;
use crate::config::keybindings::{
    resolve_action, InterceptAction, KeyNode, KeybindingTree, SessionManagerBindings,
    ShortcutBindings, TreeKey,
};
use crate::protocol::{Action, ClientAction, RemuxCommand};
use crate::server::compositor::{
    box_bottom_line, box_rule_line, box_top_line_titled, BOX_HORIZONTAL, BOX_VERTICAL,
};

// ---------------------------------------------------------------------------
// Mode
// ---------------------------------------------------------------------------

/// The current input mode.
///
/// - **Normal** (default): all keys are forwarded to the PTY except the
///   leader key, which transitions to Command mode.
/// - **Command**: keybinding tree navigation (which-key).
/// - **Visual**: scrollback navigation and text selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Normal,
    Command,
    Visual,
    CommandPalette,
    Search,
    SessionManager,
}

impl Mode {
    /// The name `ClientMessage::ModeChanged` carries for this mode.
    pub fn wire_name(self) -> &'static str {
        match self {
            Mode::Normal => "NORMAL",
            Mode::Command => "COMMAND",
            Mode::Visual => "VISUAL",
            Mode::CommandPalette => "PALETTE",
            Mode::Search => "SEARCH",
            Mode::SessionManager => "SESSION_MANAGER",
        }
    }
}

// ---------------------------------------------------------------------------
// SelectionMode
// ---------------------------------------------------------------------------

/// The type of selection active in Visual mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectionMode {
    /// No selection active.
    None,
    /// Character-wise selection.
    Character,
    /// Line-wise selection.
    Line,
}

// ---------------------------------------------------------------------------
// VisualState
// ---------------------------------------------------------------------------

/// State for Visual mode scrollback navigation and selection.
#[derive(Debug, Clone)]
pub struct VisualState {
    /// Number of lines scrolled up from the bottom of the scrollback buffer.
    pub scroll_offset: usize,
    /// Cursor row within the visible area.
    pub cursor_row: usize,
    /// Cursor column.
    pub cursor_col: usize,
    /// Start position of the selection in scrollback coordinates (row, col).
    pub selection_start: Option<(usize, usize)>,
    /// The current selection mode.
    pub selection_mode: SelectionMode,
    /// Current search query, if any.
    pub search_query: Option<String>,
    /// Positions of search matches as (row, col) in scrollback coordinates.
    pub search_matches: Vec<(usize, usize)>,
    /// Index into `search_matches` for the currently highlighted match.
    pub current_match: usize,
    /// Total number of scrollback lines available (set by the caller).
    pub total_lines: usize,
    /// Number of visible rows in the pane (set by the caller).
    pub visible_rows: usize,
    /// Number of visible columns in the pane (set by the caller).
    pub visible_cols: usize,
    /// The pane's x position in the composited screen buffer.
    pub pane_offset_x: u16,
    /// The pane's y position in the composited screen buffer.
    pub pane_offset_y: u16,
}

impl VisualState {
    /// Create a new `VisualState` positioned at the bottom of the scrollback.
    pub fn new(visible_rows: usize, total_lines: usize) -> Self {
        Self::with_cols(visible_rows, total_lines, 80)
    }

    /// Create a new `VisualState` with explicit column count.
    pub fn with_cols(visible_rows: usize, total_lines: usize, visible_cols: usize) -> Self {
        Self {
            scroll_offset: 0,
            cursor_row: visible_rows.saturating_sub(1),
            cursor_col: 0,
            selection_start: None,
            selection_mode: SelectionMode::None,
            search_query: None,
            search_matches: Vec::new(),
            current_match: 0,
            total_lines,
            visible_rows,
            visible_cols,
            pane_offset_x: 0,
            pane_offset_y: 0,
        }
    }

    /// Move the cursor up by one line, scrolling if needed.
    pub fn cursor_up(&mut self) {
        if self.cursor_row > 0 {
            self.cursor_row -= 1;
        } else {
            self.scroll_up(1);
        }
    }

    /// Move the cursor down by one line, scrolling if needed.
    pub fn cursor_down(&mut self) {
        if self.cursor_row < self.visible_rows.saturating_sub(1) {
            self.cursor_row += 1;
        } else {
            self.scroll_down(1);
        }
    }

    /// Scroll up by `n` lines.
    pub fn scroll_up(&mut self, n: usize) {
        let max_offset = self.total_lines.saturating_sub(self.visible_rows);
        self.scroll_offset = (self.scroll_offset + n).min(max_offset);
    }

    /// Scroll down by `n` lines.
    pub fn scroll_down(&mut self, n: usize) {
        self.scroll_offset = self.scroll_offset.saturating_sub(n);
    }

    /// Scroll up by half a page.
    pub fn half_page_up(&mut self) {
        let half = self.visible_rows / 2;
        self.scroll_up(half);
    }

    /// Scroll down by half a page.
    pub fn half_page_down(&mut self) {
        let half = self.visible_rows / 2;
        self.scroll_down(half);
    }

    /// Jump to the top of the scrollback buffer.
    pub fn jump_to_top(&mut self) {
        let max_offset = self.total_lines.saturating_sub(self.visible_rows);
        self.scroll_offset = max_offset;
        self.cursor_row = 0;
    }

    /// Jump to the bottom of the scrollback buffer.
    pub fn jump_to_bottom(&mut self) {
        self.scroll_offset = 0;
        self.cursor_row = self.visible_rows.saturating_sub(1);
    }

    /// Start or toggle character-wise selection.
    pub fn start_char_selection(&mut self) {
        if self.selection_mode == SelectionMode::Character {
            self.selection_mode = SelectionMode::None;
            self.selection_start = None;
        } else {
            self.selection_mode = SelectionMode::Character;
            self.selection_start = Some(self.scrollback_cursor_pos());
        }
    }

    /// Start or toggle line-wise selection.
    pub fn start_line_selection(&mut self) {
        if self.selection_mode == SelectionMode::Line {
            self.selection_mode = SelectionMode::None;
            self.selection_start = None;
        } else {
            self.selection_mode = SelectionMode::Line;
            self.selection_start = Some(self.scrollback_cursor_pos());
        }
    }

    /// Move to the next search match.
    pub fn next_match(&mut self) {
        if !self.search_matches.is_empty() {
            self.current_match = (self.current_match + 1) % self.search_matches.len();
        }
    }

    /// Move to the previous search match.
    pub fn prev_match(&mut self) {
        if !self.search_matches.is_empty() {
            self.current_match = if self.current_match == 0 {
                self.search_matches.len() - 1
            } else {
                self.current_match - 1
            };
        }
    }

    /// Move the cursor left by one column.
    pub fn cursor_left(&mut self) {
        self.cursor_col = self.cursor_col.saturating_sub(1);
    }

    /// Move the cursor right by one column, clamped to the visible width.
    pub fn cursor_right(&mut self, max_col: usize) {
        if self.cursor_col < max_col.saturating_sub(1) {
            self.cursor_col += 1;
        }
    }

    /// Get the cursor position in scrollback coordinates.
    pub fn scrollback_cursor_pos(&self) -> (usize, usize) {
        let row = self
            .total_lines
            .saturating_sub(self.scroll_offset + self.visible_rows)
            + self.cursor_row;
        (row, self.cursor_col)
    }

    /// Return the selection range as `(start, end)` in scrollback coordinates,
    /// ordered so that `start <= end`. Returns `None` if no selection is active.
    pub fn selection_range(&self) -> Option<((usize, usize), (usize, usize))> {
        let start = self.selection_start?;
        if self.selection_mode == SelectionMode::None {
            return None;
        }
        let end = self.scrollback_cursor_pos();
        if start <= end {
            Some((start, end))
        } else {
            Some((end, start))
        }
    }

    /// Reset the visual state (selection and search).
    pub fn reset(&mut self) {
        self.selection_mode = SelectionMode::None;
        self.selection_start = None;
        self.search_query = None;
        self.search_matches.clear();
        self.current_match = 0;
    }
}

// ---------------------------------------------------------------------------
// SearchPhase / SearchState
// ---------------------------------------------------------------------------

/// The phase of a search-mode interaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchPhase {
    /// The user is typing a search query.
    Prompt,
    /// The user is navigating between matches.
    Navigation,
}

/// State for Search mode.
#[derive(Debug, Clone)]
pub struct SearchState {
    /// The query buffer (characters typed so far).
    pub query_buffer: String,
    /// The confirmed query (after Enter).
    pub confirmed_query: Option<String>,
    /// Match positions as (line, column) in the scrollback content.
    pub matches: Vec<(usize, usize)>,
    /// Index of the currently highlighted match.
    pub current_match: usize,
    /// Current search phase.
    pub phase: SearchPhase,
    /// Total number of lines in the scrollback content (used to determine
    /// which matches are visible on screen).
    pub scrollback_line_count: usize,
}

impl SearchState {
    /// Create a new `SearchState` in the Prompt phase.
    pub fn new() -> Self {
        Self {
            query_buffer: String::new(),
            confirmed_query: None,
            matches: Vec::new(),
            current_match: 0,
            phase: SearchPhase::Prompt,
            scrollback_line_count: 0,
        }
    }

    /// Move to the next match (with wrapping).
    pub fn next_match(&mut self) {
        if !self.matches.is_empty() {
            self.current_match = (self.current_match + 1) % self.matches.len();
        }
    }

    /// Move to the previous match (with wrapping).
    pub fn prev_match(&mut self) {
        if !self.matches.is_empty() {
            self.current_match = if self.current_match == 0 {
                self.matches.len() - 1
            } else {
                self.current_match - 1
            };
        }
    }

    /// Compute substring matches given scrollback lines and a query.
    pub fn compute_matches(lines: &[String], query: &str) -> Vec<(usize, usize)> {
        if query.is_empty() {
            return Vec::new();
        }
        let query_lower = query.to_lowercase();
        let mut results = Vec::new();
        for (line_idx, line) in lines.iter().enumerate() {
            let line_lower = line.to_lowercase();
            let mut start = 0;
            while let Some(pos) = line_lower[start..].find(&query_lower) {
                results.push((line_idx, start + pos));
                start += pos + 1;
            }
        }
        results
    }
}

// ---------------------------------------------------------------------------
// InputAction
// ---------------------------------------------------------------------------

/// The result of processing a single key event.
#[derive(Debug, Clone, PartialEq)]
pub enum InputAction {
    /// Send raw bytes to the active pane's PTY (Normal mode).
    SendToPty(Vec<u8>),
    /// Execute one or more Remux commands (Command/Visual mode).
    Execute(RemuxCommand),
    /// Execute an action chain (multiple commands in sequence).
    ExecuteChain(Vec<RemuxCommand>),
    /// Send a command to the named connection, which need not be the
    /// foreground one. A context-menu rename of a sidebar row ends here.
    ExecuteOn { conn: ConnId, command: RemuxCommand },
    /// The input mode changed.
    ModeChanged(Mode),
    /// Show the which-key popup for a group.
    ///
    /// `shortcuts` carries the global Alt shortcuts as `(notation, label)`
    /// pairs; it is populated for the root/main menu and empty for nested
    /// sub-group pages.
    ShowWhichKey {
        label: String,
        entries: Vec<(String, String)>,
        shortcuts: Vec<(String, String)>,
    },
    /// Execute a command AND keep/show the which-key popup for a (sticky)
    /// group, so the user can keep triggering the group's actions (e.g. the
    /// Resize submenu).
    ExecuteAndShowWhichKey {
        command: RemuxCommand,
        label: String,
        entries: Vec<(String, String)>,
        shortcuts: Vec<(String, String)>,
    },
    /// Hide the which-key popup.
    HideWhichKey,
    /// Yank (copy) the selected text to the clipboard.
    YankToClipboard(String),
    /// Open the scrollback in the user's editor.
    EditInEditor,
    /// Enter search mode (prompt the user for a search query).
    SearchPrompt,
    /// Search query confirmed -- request scrollback from server.
    SearchConfirm(String),
    /// Search cancelled -- exit search mode.
    SearchCancel,
    /// Search match navigation changed -- re-render prompt.
    SearchNavigate,
    /// Update the visual mode scroll offset.
    VisualScroll { offset: usize },
    /// Navigate to the current search match in Visual mode. The visual state's
    /// `current_match` has already been advanced by `n`/`N`/`p`; the handler
    /// moves the cursor to that match and scrolls the view if it is off-screen.
    VisualMatchNav,
    /// Activate the rename overlay for pane or tab renaming.
    ActivateRenameOverlay,
    /// The rename overlay buffer was updated (for status bar display).
    RenameUpdate(String),
    /// Open the command palette.
    CommandPaletteOpen,
    /// The command palette input/filter was updated.
    CommandPaletteUpdate,
    /// Tab completion was triggered in the command palette.
    CommandPaletteComplete,
    /// A command was selected/executed from the command palette.
    CommandPaletteExecute,
    /// The command palette was closed.
    CommandPaletteClose,
    /// Open the session manager overlay.
    SessionManagerOpen,
    /// Connect to a remote (dest or alias), opening the session manager so the
    /// remote and its sessions become visible.
    RemoteConnect(String),
    /// Disconnect the named remote (from the `RemoteDisconnect` command). The
    /// session manager's `d y` reaches the same code through
    /// [`SessionManagerAction::DisconnectRemote`].
    RemoteDisconnect(String),
    /// Close the session manager overlay.
    SessionManagerClose,
    /// An action from the session manager (switch, delete, create, etc.).
    SessionManagerAction(crate::client::session_manager::SessionManagerAction),
    /// Re-render the session manager overlay (after sub-mode state changes).
    SessionManagerUpdate,
    /// Create a new session with the given name and switch to it.
    NewSession(String),
    /// Open folder selection popup (request folder list from server).
    FolderSelectOpen,
    /// Folder selection popup updated (re-render needed).
    FolderSelectUpdate,
    /// Folder selection completed - move session to chosen folder.
    FolderSelectConfirm {
        session: String,
        folder: Option<String>,
    },
    /// Folder selection cancelled.
    FolderSelectClose,
    /// Open the session quick-switch overlay.
    SessionSwitchOpen,
    /// Session quick-switch overlay updated (re-render needed).
    SessionSwitchUpdate,
    /// Session quick-switch confirmed - switch to the named session on the
    /// given server (may be a different server than the current foreground).
    SessionSwitchConfirm { server: ConnId, session: String },
    /// Session quick-switch cancelled.
    SessionSwitchClose,
    /// Toggle to the previously-attached session ("last session"). Handled
    /// entirely client-side by the event loop, which tracks the current and
    /// previous attached `(server, session)`.
    SessionSwitchLast,
    /// Open the agent switcher overlay. The event loop seeds it and subscribes
    /// to every connection's agent list while it is open.
    AgentSwitchOpen,
    /// Agent switcher updated (re-render needed).
    AgentSwitchUpdate,
    /// Agent switcher confirmed: go to that pane through the client's one jump
    /// path.
    AgentSwitchConfirm(crate::client::tree_model::JumpTarget),
    /// Agent switcher closed without a jump.
    AgentSwitchClose,
    /// Open the tab picker for moving the focused pane. The event loop builds
    /// the overlay, because it knows which connection the command goes to.
    TabPickerOpen,
    /// Tab picker updated (re-render needed).
    TabPickerUpdate,
    /// Tab picker confirmed: move the focused pane on `conn` to the tab with
    /// this id in `session`, or to a new tab in `session` when `tab_id` is
    /// `None`. `current` is the session the pane is in, as the picker's tree
    /// named it. `pane` is the pane the picker was opened for, `None` for the
    /// focused one.
    TabPickerConfirm {
        conn: ConnId,
        session: String,
        tab_id: Option<u64>,
        current: String,
        pane: Option<crate::protocol::PaneId>,
    },
    /// Tab picker closed without a move.
    TabPickerClose,
    /// Open the layout switcher. The event loop builds the overlay, because it
    /// knows which connection holds the active tab.
    LayoutSwitchOpen,
    /// Layout switcher updated (re-render needed).
    LayoutSwitchUpdate,
    /// Layout switcher confirmed: switch `target` to `name` on `conn`.
    LayoutSwitchConfirm {
        conn: ConnId,
        target: LayoutTarget,
        name: String,
    },
    /// Layout switcher closed without a change.
    LayoutSwitchClose,
    // -- Views (client-only virtual tabs; never forwarded to the server) --
    /// Create a new empty view with the given name and activate it.
    NewView(String),
    /// Activate an existing view by index (selected from the session switcher's
    /// Views section). Mirrors `NewView` activation but for an existing view.
    ViewActivate { index: usize },
    /// Open the view-picker overlay to add the current focused pane to a view.
    ViewAddPaneOpen,
    /// Remove the focused cell from the active view.
    ViewRemovePane,
    /// Go to the focused cell's own pane, in its session and tab.
    ViewGotoTab,
    /// Repaint the whole screen and re-send the terminal modes.
    Redraw,
    /// Turn mirror mode on or off. The main loop decides which, because only
    /// it knows the scope that is armed.
    MirrorToggle,
    /// A bare `Esc` while mirror mode is armed: leave mirror mode. The key is
    /// consumed, so no pane receives it.
    MirrorExit,
    /// Rename the active view to the given name (empty = no-op).
    ViewRename(String),
    /// Cycle the active view's layout (Grid -> Monocle -> ...).
    ViewLayoutNext,
    /// Close (deactivate) the active view for THIS terminal only, returning to
    /// the server frame; the shared view persists for other terminals.
    ViewClose,
    /// Delete the active view for EVERYONE (a shared `ViewDelete`); every
    /// terminal displaying it is dropped back to a session by the resync.
    ViewDelete,
    /// The view-picker highlight moved (re-render needed).
    ViewPickerUpdate,
    /// The view picker was confirmed: `Some(i)` = add to existing view `i`,
    /// `None` = create a new auto-named view and add to it.
    ViewPickerConfirm { view: Option<usize> },
    /// The view picker was cancelled.
    ViewPickerClose,
    /// A sidebar action the main loop applies to the `Chrome`.
    Sidebar(SidebarIntent),
    /// No action to take.
    None,
}

/// What a sidebar `ClientAction` asks the main loop to do.
///
/// The chrome lives in the main loop, not in the `InputHandler`, so these are
/// intents rather than mutations -- the same shape the view actions use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SidebarIntent {
    /// Show or hide the sidebar on this edge.
    Toggle(crate::client::chrome::SidebarEdge),
    /// Focus the sidebar on this edge, opening it if hidden.
    Focus(crate::client::chrome::SidebarEdge),
    /// Move focus to the next visible panel, then back to the content area.
    Cycle,
}

// ---------------------------------------------------------------------------
// KeybindingState
// ---------------------------------------------------------------------------

/// Tracks the current position in the keybinding tree during a multi-key
/// sequence in Normal mode.
#[derive(Debug, Clone)]
pub struct KeybindingState {
    current_path: Vec<TreeKey>,
}

impl KeybindingState {
    pub fn new() -> Self {
        Self {
            current_path: Vec::new(),
        }
    }

    pub fn reset(&mut self) {
        self.current_path.clear();
    }

    pub fn is_at_root(&self) -> bool {
        self.current_path.is_empty()
    }

    pub fn push(&mut self, key: TreeKey) {
        self.current_path.push(key);
    }

    pub fn path(&self) -> &[TreeKey] {
        &self.current_path
    }

    /// Initialize the state at a given tree path (for entering Command mode
    /// at a non-root group via modifier shortcuts).
    pub fn set_path(&mut self, path: &[TreeKey]) {
        self.current_path = path.to_vec();
    }
}

impl Default for KeybindingState {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// InputHandler
// ---------------------------------------------------------------------------

/// Processes raw key events and produces [`InputAction`]s based on the current
/// mode and keybinding configuration.
#[derive(Debug)]
pub struct InputHandler {
    /// Current input mode.
    pub mode: Mode,
    /// The leader key that transitions from Normal to Command mode.
    leader_key: KeyEvent,
    /// State for multi-key Command-mode sequences.
    keybinding_state: KeybindingState,
    /// The keybinding tree (owned clone from config).
    keybinding_tree: KeybindingTree,
    /// State for Visual mode scrollback navigation.
    pub visual_state: Option<VisualState>,
    /// Pending 'g' key for gg motion in visual mode.
    pending_g: bool,
    /// Rename overlay state. When `Some`, keystrokes are captured for inline
    /// text input rather than being dispatched to the normal mode handler.
    pub rename_overlay: Option<RenameOverlay>,
    /// Modifier shortcut bindings for Normal mode (e.g. Alt-h, Alt-p).
    shortcut_bindings: ShortcutBindings,
    /// Chord bindings for the session-manager overlay (injected into the
    /// overlay state when it is opened).
    session_manager_bindings: SessionManagerBindings,
    /// The Views rows the user has open in the session manager. The overlay's
    /// model is new on every open, so this holds them for the client's lifetime.
    /// It is copied after every overlay key and not at close, because the
    /// overlay closes from many sites and none of them changes expansion.
    view_expansion: HashSet<String>,
    /// Command palette state. When `Some`, the palette overlay is active.
    pub command_palette: Option<CommandPaletteState>,
    /// State for Search mode.
    pub search_state: Option<SearchState>,
    /// State for Session Manager mode.
    pub session_manager: Option<crate::client::session_manager::SessionManagerState>,
    /// Whether the focused pane has DECCKM (application cursor keys) active.
    pub application_cursor_keys: bool,
    /// Whether the focused pane has asked for bracketed paste (mode 2004).
    ///
    /// Initialised `true`, unlike DECCKM beside it, and for the same reason the
    /// wire field defaults `true`: before the first frame arrives we do not know
    /// the pane's mode, and the safe unknown is the behaviour remux already had
    /// (always wrap). Starting `false` would drop the markers for a shell that
    /// wants them if a paste ever beat the first render.
    pub bracketed_paste: bool,
    /// State for the folder selection overlay.
    pub folder_select: Option<FolderSelectOverlay>,
    /// State for the session quick-switch overlay.
    pub session_switch: Option<SessionSwitchOverlay>,
    /// The agent switcher overlay, while it is open.
    pub agent_switch: Option<AgentSwitchOverlay>,
    /// State for the view-picker overlay (choose which View to add a pane to).
    pub view_picker: Option<ViewPickerOverlay>,
    /// The tab picker for moving the focused pane, while it is open.
    pub tab_picker: Option<TabPickerOverlay>,
    /// The layout switcher, while it is open.
    pub layout_switch: Option<LayoutSwitchOverlay>,
    /// The id of the last layout list request sent. See [`LayoutSwitchOverlay`].
    layout_request: u64,
    /// Whether we are waiting for scrollback content to open in an editor.
    pub pending_editor_open: bool,
    /// The right-click context menu, while it is open. The main loop routes
    /// its keys and clicks before any other consumer, so no handler here reads
    /// it; it lives on the handler so the overlay relay finds it.
    pub context_menu: Option<crate::client::context_menu::ContextMenu>,
    /// What the open rename prompt renames when it was opened from a context
    /// menu, which names its target. `None` for a prompt opened by a key, which
    /// renames the focused entity.
    pub rename_explicit: Option<crate::client::context_menu::RenameFor>,
    /// Mirror mode is armed. A flag over Normal mode rather than a [`Mode`],
    /// so a prefix chord or an overlay returns to a Normal that is still
    /// mirroring. Written only by the main loop's `arm_mirror` and
    /// `end_mirror`, outside tests.
    pub mirror: bool,
    /// The notice on the View bar, drawn only on the View it names. Written
    /// by the main loop's `show_view_notice`, cleared there.
    pub view_notice: Option<crate::client::view::ViewNotice>,
}

/// Inline text input overlay state used for rename operations.
/// This is not a separate mode -- it sits on top of the current mode.
#[derive(Debug, Clone)]
pub struct RenameOverlay {
    /// The text buffer being edited.
    pub buffer: String,
    /// Cursor position within the buffer.
    pub cursor: usize,
    /// The command to execute when the user confirms (Enter).
    /// `PaneRename` or `TabRename`.
    pub target: RenameTarget,
}

/// What entity the rename overlay is targeting.
#[derive(Debug, Clone, PartialEq)]
pub enum RenameTarget {
    Pane,
    Tab,
    Session,
    /// Only ever paired with `rename_explicit`, which names the folder.
    Folder,
    NewSession,
    /// Naming a brand-new client-side View (prompted before it is created).
    NewView,
    /// Renaming the currently-active client-side View.
    ViewRename,
}

/// Folder selection overlay for moving the current session to a different folder.
#[derive(Debug, Clone)]
pub struct FolderSelectOverlay {
    /// Available folder names (index 0 is always "(none)" for top-level).
    pub folders: Vec<String>,
    /// Currently highlighted folder index.
    pub selected: usize,
    /// The session name being moved.
    pub session_name: String,
}

impl FolderSelectOverlay {
    /// Render the folder selection popup as draw commands.
    pub fn render(
        &self,
        screen_cols: u16,
        screen_rows: u16,
        theme: &crate::config::theme::Theme,
    ) -> Vec<crate::client::whichkey::DrawCommand> {
        use crate::client::whichkey::DrawCommand;
        let mut commands = Vec::new();

        let popup_width = 40u16.min(screen_cols);
        let popup_height = (self.folders.len() as u16 + 4).min(screen_rows);
        let start_x = (screen_cols.saturating_sub(popup_width)) / 2;
        let start_y = (screen_rows.saturating_sub(popup_height)) / 2;

        let fg = theme.whichkey_fg;
        let bg = theme.whichkey_bg;
        let sel_fg = theme.whichkey_bg;
        let sel_bg = theme.whichkey_fg;
        let border_fg = theme.separator_fg;
        let inner_width = (popup_width - 2) as usize;

        // Fill background
        for row in 0..popup_height {
            commands.push(DrawCommand {
                x: start_x,
                y: start_y + row,
                text: " ".repeat(popup_width as usize),
                fg,
                bg,
            });
        }

        // Top border with title
        let title = " Move to Folder ";
        let border_len = inner_width.saturating_sub(title.len());
        let left_b = border_len / 2;
        let right_b = border_len - left_b;
        commands.push(DrawCommand {
            x: start_x,
            y: start_y,
            text: box_top_line_titled(left_b, title, right_b),
            fg: border_fg,
            bg,
        });

        // Folder list
        for (i, folder) in self.folders.iter().enumerate() {
            let y = start_y + 1 + i as u16;
            if y >= start_y + popup_height - 2 {
                break;
            }
            let is_selected = i == self.selected;
            let text = format!("  {}", folder);
            let padded = if text.len() >= inner_width {
                text.chars().take(inner_width).collect::<String>()
            } else {
                format!("{}{}", text, " ".repeat(inner_width - text.len()))
            };

            let (row_fg, row_bg) = if is_selected {
                (sel_fg, sel_bg)
            } else {
                (fg, bg)
            };

            commands.push(DrawCommand {
                x: start_x,
                y,
                text: BOX_VERTICAL.to_string(),
                fg: border_fg,
                bg,
            });
            commands.push(DrawCommand {
                x: start_x + 1,
                y,
                text: padded,
                fg: row_fg,
                bg: row_bg,
            });
            commands.push(DrawCommand {
                x: start_x + 1 + inner_width as u16,
                y,
                text: BOX_VERTICAL.to_string(),
                fg: border_fg,
                bg,
            });
        }

        // Fill empty rows if needed
        let content_rows = self
            .folders
            .len()
            .min((popup_height as usize).saturating_sub(3));
        for row_idx in content_rows..(popup_height as usize).saturating_sub(3) {
            let y = start_y + 1 + row_idx as u16;
            commands.push(DrawCommand {
                x: start_x,
                y,
                text: BOX_VERTICAL.to_string(),
                fg: border_fg,
                bg,
            });
            commands.push(DrawCommand {
                x: start_x + 1,
                y,
                text: " ".repeat(inner_width),
                fg,
                bg,
            });
            commands.push(DrawCommand {
                x: start_x + 1 + inner_width as u16,
                y,
                text: BOX_VERTICAL.to_string(),
                fg: border_fg,
                bg,
            });
        }

        // Separator line
        let help_y = start_y + popup_height - 2;
        let sep_line = box_rule_line(inner_width);
        commands.push(DrawCommand {
            x: start_x,
            y: help_y,
            text: sep_line,
            fg: border_fg,
            bg,
        });

        // Bottom border
        let help_line_y = start_y + popup_height - 1;
        let bottom_line = box_bottom_line(inner_width);
        commands.push(DrawCommand {
            x: start_x,
            y: help_line_y,
            text: bottom_line,
            fg: border_fg,
            bg,
        });

        commands
    }
}

/// View-picker overlay: choose which View to add the current focused pane to.
///
/// Row 0 is always the "New view" sentinel; existing views occupy rows
/// `1..=names.len()`. Modeled on [`FolderSelectOverlay`] for its simple
/// single-column list rendering.
#[derive(Debug, Clone)]
pub struct ViewPickerOverlay {
    /// Existing view names, parallel to the event loop's `views` vector.
    pub names: Vec<String>,
    /// Highlighted row (0 = "New view"; `i+1` = existing view `i`).
    pub selected: usize,
}

impl ViewPickerOverlay {
    /// Create a picker listing the given existing views. The highlight starts
    /// on the "New view" sentinel row.
    pub fn new(names: Vec<String>) -> Self {
        Self { names, selected: 0 }
    }

    /// Total selectable rows including the "New view" sentinel.
    fn row_count(&self) -> usize {
        self.names.len() + 1
    }

    /// Resolve the current selection to a confirm target: `None` for the
    /// "New view" sentinel, `Some(i)` for existing view `i`.
    pub fn target(&self) -> Option<usize> {
        if self.selected == 0 {
            None
        } else {
            Some(self.selected - 1)
        }
    }

    /// The label shown for a row: index 0 is the sentinel, the rest are views.
    fn row_label(&self, row: usize) -> String {
        if row == 0 {
            "\u{FF0B} New view".to_string()
        } else {
            format!("  {}", self.names[row - 1])
        }
    }

    /// Render the view picker as draw commands (mirrors `FolderSelectOverlay`).
    pub fn render(
        &self,
        screen_cols: u16,
        screen_rows: u16,
        theme: &crate::config::theme::Theme,
    ) -> Vec<crate::client::whichkey::DrawCommand> {
        use crate::client::whichkey::DrawCommand;
        let mut commands = Vec::new();

        let rows = self.row_count();
        let popup_width = 40u16.min(screen_cols);
        let popup_height = (rows as u16 + 2).min(screen_rows);
        let start_x = (screen_cols.saturating_sub(popup_width)) / 2;
        let start_y = (screen_rows.saturating_sub(popup_height)) / 2;

        let fg = theme.whichkey_fg;
        let bg = theme.whichkey_bg;
        let sel_fg = theme.whichkey_bg;
        let sel_bg = theme.whichkey_fg;
        let border_fg = theme.separator_fg;
        let inner_width = (popup_width - 2) as usize;

        // Fill background.
        for row in 0..popup_height {
            commands.push(DrawCommand {
                x: start_x,
                y: start_y + row,
                text: " ".repeat(popup_width as usize),
                fg,
                bg,
            });
        }

        // Top border with title.
        let title = " Add Pane to View ";
        let border_len = inner_width.saturating_sub(title.len());
        let left_b = border_len / 2;
        let right_b = border_len - left_b;
        commands.push(DrawCommand {
            x: start_x,
            y: start_y,
            text: box_top_line_titled(left_b, title, right_b),
            fg: border_fg,
            bg,
        });

        // Rows.
        for row in 0..rows {
            let y = start_y + 1 + row as u16;
            if y >= start_y + popup_height - 1 {
                break;
            }
            let is_selected = row == self.selected;
            let text = self.row_label(row);
            let text_len = text.chars().count();
            let padded = if text_len >= inner_width {
                text.chars().take(inner_width).collect::<String>()
            } else {
                format!("{}{}", text, " ".repeat(inner_width - text_len))
            };
            let (row_fg, row_bg) = if is_selected {
                (sel_fg, sel_bg)
            } else {
                (fg, bg)
            };
            commands.push(DrawCommand {
                x: start_x,
                y,
                text: BOX_VERTICAL.to_string(),
                fg: border_fg,
                bg,
            });
            commands.push(DrawCommand {
                x: start_x + 1,
                y,
                text: padded,
                fg: row_fg,
                bg: row_bg,
            });
            commands.push(DrawCommand {
                x: start_x + 1 + inner_width as u16,
                y,
                text: BOX_VERTICAL.to_string(),
                fg: border_fg,
                bg,
            });
        }

        // Bottom border.
        let bottom_y = start_y + popup_height - 1;
        commands.push(DrawCommand {
            x: start_x,
            y: bottom_y,
            text: box_bottom_line(inner_width),
            fg: border_fg,
            bg,
        });

        commands
    }
}

/// A single row in the session quick-switch overlay: a session on a specific
/// server, flagged if it is the currently-attached session on that server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSwitchEntry {
    /// The server this session lives on.
    pub server: ConnId,
    /// The session name.
    pub name: String,
    /// Whether this is the currently-attached session on `server`.
    pub is_current: bool,
    /// Folder this session lives in, if any; display-only prefix — NOT part of
    /// the switch target.
    pub folder: Option<String>,
}

/// Session quick-switch overlay for rapidly switching between sessions across
/// every connected server.
#[derive(Debug, Clone, Default)]
pub struct SessionSwitchOverlay {
    /// Per-server session groups keyed by [`ConnId`]. Kept so a re-received
    /// tree for one server REPLACES that server's rows rather than duplicating
    /// them. Each value is `(name, is_current, folder)` in tree order, where
    /// `folder` is the display-only folder prefix (if any).
    groups: HashMap<ConnId, Vec<(String, bool, Option<String>)>>,
    /// Flattened, ordered rows rebuilt from `groups` on every merge: Local
    /// first, then remotes by name; tree order preserved within a server.
    pub entries: Vec<SessionSwitchEntry>,
    /// Client-only view names, in the event loop's `views` order. Set ONCE at
    /// open (views are not populated asynchronously), so their indices are
    /// stable. The combined selectable list is views FIRST, then session
    /// `entries`: `[views (0..views.len())] ++ [entries (views.len()..)]`.
    pub views: Vec<String>,
    /// Currently highlighted index in the combined `[views ++ entries]` space.
    pub selected: usize,
    /// Whether `selected` has been snapped to the current session (or moved by
    /// the user) yet. Once set, later async merges never re-snap the highlight.
    pub selection_initialized: bool,
}

impl SessionSwitchOverlay {
    /// Create an empty overlay (no sessions known yet).
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the client-only view names shown at the top of the switcher. Called
    /// ONCE by the open handler; views have stable indices in the combined
    /// `[views ++ entries]` selection space so later async session-tree merges
    /// never shift them.
    pub fn set_views(&mut self, names: Vec<String>) {
        self.views = names;
    }

    /// Merge (replacing) one server's sessions into the overlay and rebuild the
    /// flat, ordered `entries` list. Re-merging the same server replaces its
    /// prior rows instead of appending, so per-server trees arriving
    /// asynchronously never duplicate.
    pub fn merge_server(&mut self, server: ConnId, sessions: Vec<(String, bool, Option<String>)>) {
        self.groups.insert(server, sessions);
        self.rebuild();
    }

    /// Rebuild `entries` from `groups` with a stable order: Local first, then
    /// remotes sorted by name; within a server, tree order is preserved.
    fn rebuild(&mut self) {
        let mut entries = Vec::new();
        if let Some(sessions) = self.groups.get(&ConnId::Local) {
            for (name, is_current, folder) in sessions {
                entries.push(SessionSwitchEntry {
                    server: ConnId::Local,
                    name: name.clone(),
                    is_current: *is_current,
                    folder: folder.clone(),
                });
            }
        }
        let mut remote_names: Vec<&String> = self
            .groups
            .keys()
            .filter_map(|id| match id {
                ConnId::Remote(name) => Some(name),
                ConnId::Local => None,
            })
            .collect();
        remote_names.sort();
        for name in remote_names {
            let server = ConnId::Remote(name.clone());
            if let Some(sessions) = self.groups.get(&server) {
                for (sname, is_current, folder) in sessions {
                    entries.push(SessionSwitchEntry {
                        server: server.clone(),
                        name: sname.clone(),
                        is_current: *is_current,
                        folder: folder.clone(),
                    });
                }
            }
        }
        // Keep the highlight on the entry the user had chosen, by IDENTITY
        // (`(server, name)`), not by index.
        //
        // `rebuild` runs on every `SessionTree`, which is now also an
        // unsolicited push on any structural change (the sidebar's session-tree
        // panel subscribes to it). Local is prepended ahead of the remotes, so a
        // merge for one server shifts every entry below it -- an index-preserved
        // highlight silently retargets. A view row's index is stable here,
        // because `rebuild` never touches `views`.
        let previously_selected = self
            .selected
            .checked_sub(self.views.len())
            .and_then(|i| self.entries.get(i))
            .map(|e| (e.server.clone(), e.name.clone()));

        self.entries = entries;

        if let Some((server, name)) = previously_selected {
            if let Some(idx) = self
                .entries
                .iter()
                .position(|e| e.server == server && e.name == name)
            {
                self.selected = self.views.len() + idx;
            }
        }
        // On the first merge that carries the current session, snap the
        // highlight to it so the popup opens showing which session is current.
        // If no current entry has arrived yet, leave `selection_initialized`
        // false so a later tree carrying it can still snap.
        if !self.selection_initialized {
            if let Some(idx) = self.entries.iter().position(|e| e.is_current) {
                // Selection lives in combined `[views ++ entries]` space, so the
                // current session's row is offset past the leading view rows.
                self.selected = self.views.len() + idx;
                self.selection_initialized = true;
            }
        }
        if self.selected >= self.views.len() + self.entries.len() {
            self.selected = 0;
        }
    }

    /// The label shown for an entry: the session name, prefixed with its
    /// folder (`folder/name`) when it lives in one. Remote sessions are grouped
    /// under a labeled separator row instead of carrying a `server: ` prefix.
    /// The folder prefix is display-only and is NOT part of the switch target.
    fn entry_label(entry: &SessionSwitchEntry) -> String {
        match &entry.folder {
            Some(f) if !f.is_empty() => format!("{f}/{}", entry.name),
            _ => entry.name.clone(),
        }
    }

    /// Whether a group-separator header must be drawn *before* the entry whose
    /// server is `cur`, given the previous entry's server (`None` for the first
    /// entry). A remote-only list labels its first group; a Local-first list is
    /// normally headerless (Local sits directly under the title). BUT when a
    /// Views section precedes the session list, the first group MUST be labeled
    /// too -- otherwise the Local rows appear to sit under the "Views" header.
    /// A header is drawn on every group boundary thereafter regardless.
    fn separator_before(prev: Option<&ConnId>, cur: &ConnId, views_present: bool) -> bool {
        match prev {
            None => views_present || matches!(cur, ConnId::Remote(_)),
            Some(prev) => prev != cur,
        }
    }

    /// Display name for a group-separator header.
    fn server_display(server: &ConnId) -> String {
        match server {
            ConnId::Remote(name) => name.clone(),
            ConnId::Local => "Local".to_string(),
        }
    }

    /// Render the session switch popup as draw commands.
    pub fn render(
        &self,
        screen_cols: u16,
        screen_rows: u16,
        theme: &crate::config::theme::Theme,
    ) -> Vec<crate::client::whichkey::DrawCommand> {
        let mut rows = Vec::new();
        // Views section (client-only virtual tabs) comes FIRST, above the
        // session groups, under a labeled "Views" header. Selection indices
        // `0..views.len()` map to these rows.
        if !self.views.is_empty() {
            rows.push(SwitchRow::Header("Views".to_string()));
            for (i, name) in self.views.iter().enumerate() {
                rows.push(SwitchRow::item(format!("  {name}"), i == self.selected));
            }
        }
        let views_present = !self.views.is_empty();
        let mut prev_server: Option<&ConnId> = None;
        for (i, entry) in self.entries.iter().enumerate() {
            // A group-separator header when the server group changes (and,
            // when a Views section precedes the list, before the first group so
            // the Local rows are clearly under their own "Local" header).
            if Self::separator_before(prev_server, &entry.server, views_present) {
                rows.push(SwitchRow::Header(Self::server_display(&entry.server)));
            }
            prev_server = Some(&entry.server);
            // Session entries occupy the combined-index region after the views.
            // The currently-attached session on its server is marked with a
            // leading '*' (one per connected server may be marked).
            let marker = if entry.is_current { "* " } else { "  " };
            rows.push(SwitchRow::item(
                format!("{marker}{}", Self::entry_label(entry)),
                self.views.len() + i == self.selected,
            ));
        }
        render_switch_popup(" Switch Session ", &rows, screen_cols, screen_rows, theme)
    }
}

/// The agent switcher: every pane running an agent, on every connected server,
/// for jumping to.
///
/// The list, its order, its labels, its notes and its state colours are the
/// agents panel's own (`sidebar::agents`), and navigation is the panels' shared
/// [`NavList`](crate::client::sidebar::nav::NavList), so a selection the user
/// has moved survives a refresh by identity exactly as it does in the panel.
#[derive(Debug)]
pub struct AgentSwitchOverlay {
    roster: crate::client::sidebar::agents::AgentRoster,
    rows: Vec<crate::client::sidebar::agents::AgentRow>,
    nav: crate::client::sidebar::nav::NavList,
    /// Whether any connection has reported yet, so an empty list reads as
    /// "no agents" only once it is an answer rather than a pending question.
    heard: bool,
    /// Whether the user has moved the selection. Until they have, it stays on
    /// row 0. Following the first row's identity instead would pin it to
    /// whichever connection answered first, and a remote that answers before
    /// the local server ends up last once the local rows sort ahead of it.
    moved: bool,
    /// The pane the user is in, as `(connection, pane)`. Its row gets the
    /// current-pane background unless the selection is on it.
    current: Option<(ConnId, crate::server::layout::PaneId)>,
    /// The resolved colours for the state markers and the current row. Taken
    /// from the compositor theme when the overlay opens, because the overlay
    /// renders against the client theme alone.
    theme: crate::config::theme::CompositorTheme,
}

impl AgentSwitchOverlay {
    /// An overlay seeded with whatever `roster` already holds. `heard` says
    /// whether that is a real answer: a roster kept fresh by a live subscription
    /// is one even when empty.
    pub fn new(
        roster: crate::client::sidebar::agents::AgentRoster,
        heard: bool,
        theme: crate::config::theme::CompositorTheme,
    ) -> Self {
        let mut overlay = Self {
            roster,
            rows: Vec::new(),
            nav: crate::client::sidebar::nav::NavList::new(),
            heard,
            moved: false,
            current: None,
            theme,
        };
        overlay.rebuild();
        overlay
    }

    /// Take `conn`'s latest agent list.
    pub fn apply_agents(
        &mut self,
        conn: &ConnId,
        agents: &[crate::protocol::AgentEntry],
        supported: bool,
    ) {
        self.roster.apply(conn, agents, supported);
        self.heard = true;
        self.rebuild();
    }

    /// Forget a connection that went away.
    pub fn drop_conn(&mut self, conn: &ConnId) {
        if self.current.as_ref().is_some_and(|(c, _)| c == conn) {
            self.current = None;
        }
        if self.roster.drop_conn(conn) {
            self.rebuild();
        }
    }

    /// Record the pane the user is in.
    pub fn set_current(&mut self, current: Option<(ConnId, crate::server::layout::PaneId)>) {
        self.current = current;
    }

    fn rebuild(&mut self) {
        let previous = self.rows.get(self.nav.selected()).map(|r| r.key());
        self.rows = self.roster.rows();
        if !self.moved {
            self.nav.set_selected(0);
            return;
        }
        let keys: Vec<_> = self.rows.iter().map(|r| r.key()).collect();
        self.nav.reselect(&keys, previous.as_ref());
    }

    fn navigate(&mut self, cmd: crate::client::sidebar::nav::NavKey) {
        self.nav.apply(cmd, self.rows.len());
        self.moved = true;
    }

    fn selected_target(&self) -> Option<crate::client::tree_model::JumpTarget> {
        self.rows.get(self.nav.selected()).map(|r| r.jump_target())
    }

    /// Render the agent switcher popup as draw commands.
    pub fn render(
        &self,
        screen_cols: u16,
        screen_rows: u16,
        theme: &crate::config::theme::Theme,
    ) -> Vec<crate::client::whichkey::DrawCommand> {
        use crate::client::renderer::cell_color_to_crossterm;
        use crate::client::sidebar::agents::state_fg;
        let current_bg = cell_color_to_crossterm(&self.theme.sidebar_current_bg);
        let mut rows: Vec<SwitchRow> = self
            .rows
            .iter()
            .enumerate()
            .map(|(i, row)| {
                let is_current = self.current.as_ref() == Some(&row.key());
                SwitchRow::Item {
                    // Column 1 is the state marker, the same glyph the panel
                    // draws, in its state colour on every row.
                    text: format!(" \u{25CF} {}", row.label()),
                    selected: i == self.nav.selected(),
                    marker: Some((
                        1,
                        cell_color_to_crossterm(&state_fg(row.entry.state, &self.theme)),
                    )),
                    bg: is_current.then_some(current_bg),
                }
            })
            .collect();
        if self.rows.is_empty() {
            let text = if self.heard { "  no agents" } else { "  ..." };
            rows.push(SwitchRow::item(text.to_string(), false));
        }
        for note in self.roster.notes() {
            rows.push(SwitchRow::item(format!("  {note}"), false));
        }
        render_switch_popup(" Switch Agent ", &rows, screen_cols, screen_rows, theme)
    }
}

/// The tab picker behind `PaneMoveToTab`: every tab the focused pane can move
/// to on its server, grouped by session. The session the pane is in comes
/// first, then every other session in tree order, each under a header with a
/// `+ new tab` row and its tabs. The source tab is never listed.
///
/// It is pinned to the connection that was in the foreground when it opened.
/// Its tree is read from that connection only and the command goes back to it,
/// so a foreground switch while the picker is open cannot send one server's tab
/// id to another server, and no remote's sessions are ever offered.
#[derive(Debug)]
pub struct TabPickerOverlay {
    conn: ConnId,
    pane: Option<crate::protocol::PaneId>,
    /// `None` until the first tree from `conn` arrives.
    sessions: Option<Vec<SessionChoice>>,
    /// Indexes the SELECTABLE rows only, in render order; headers are not rows
    /// of the list.
    nav: crate::client::sidebar::nav::NavList,
}

#[derive(Debug)]
struct SessionChoice {
    name: String,
    tabs: Vec<TabChoice>,
    /// `false` only for the current session when it is one tab holding one
    /// pane: the server refuses that move, so the row is not offered.
    offer_new_tab: bool,
}

#[derive(Debug)]
struct TabChoice {
    id: u64,
    /// 1-based, as the status bar and `TabGoto` number tabs.
    position: usize,
    name: String,
}

/// What a tree told the tab picker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TabPickerTree {
    /// The picker has rows to offer.
    Offer,
    /// The picker must close: there is no other session and the current one is
    /// one tab holding one pane, or the tree names no current session with an
    /// active tab.
    Nothing,
}

impl TabPickerOverlay {
    pub fn new(conn: ConnId) -> Self {
        Self::for_pane(conn, None)
    }

    /// A picker that moves `pane` rather than whichever pane is focused when
    /// Enter is pressed.
    pub fn for_pane(conn: ConnId, pane: Option<crate::protocol::PaneId>) -> Self {
        Self {
            conn,
            pane,
            sessions: None,
            nav: crate::client::sidebar::nav::NavList::new(),
        }
    }

    pub fn conn(&self) -> &ConnId {
        &self.conn
    }

    /// The session the focused pane is in, from the last tree.
    fn current_session(&self) -> Option<&str> {
        self.sessions.as_ref()?.first().map(|s| s.name.as_str())
    }

    /// [`TabPickerOverlay::apply_tree`] for a tree sent by `src`, or `None`
    /// when `src` is not the connection the picker is pinned to. The picker
    /// lists one server's tabs and sends its command back to that server, so a
    /// tree from any other connection is not its tree.
    pub fn apply_tree_from(
        &mut self,
        src: &ConnId,
        folders: &[crate::protocol::FolderTreeEntry],
        unfiled: &[crate::protocol::SessionTreeEntry],
    ) -> Option<TabPickerTree> {
        (*src == self.conn).then(|| self.apply_tree(folders, unfiled))
    }

    /// Rebuild the rows from a tree sent by [`TabPickerOverlay::conn`].
    ///
    /// The highlight follows the row it was on by `(session, tab id)`, because
    /// two tabs can share a name and a row above it can come or go. On the
    /// first tree it starts on the current session's first other tab, else its
    /// `+ new tab`, else the first tab of another session.
    pub fn apply_tree(
        &mut self,
        folders: &[crate::protocol::FolderTreeEntry],
        unfiled: &[crate::protocol::SessionTreeEntry],
    ) -> TabPickerTree {
        let all: Vec<&crate::protocol::SessionTreeEntry> = folders
            .iter()
            .flat_map(|f| f.sessions.iter())
            .chain(unfiled.iter())
            .collect();
        let Some(current) = all.iter().copied().find(|s| s.is_current) else {
            return TabPickerTree::Nothing;
        };
        let Some(source) = current.tabs.iter().position(|t| t.is_active) else {
            return TabPickerTree::Nothing;
        };
        let choices = |s: &crate::protocol::SessionTreeEntry, skip: Option<usize>| {
            s.tabs
                .iter()
                .enumerate()
                .filter(|(i, _)| Some(*i) != skip)
                .map(|(i, t)| TabChoice {
                    id: t.id,
                    position: i + 1,
                    name: t.name.clone(),
                })
                .collect::<Vec<_>>()
        };
        let sole_pane = current.tabs.len() == 1 && current.tabs[source].panes.len() <= 1;
        let sessions: Vec<SessionChoice> = std::iter::once(SessionChoice {
            name: current.name.clone(),
            tabs: choices(current, Some(source)),
            offer_new_tab: !sole_pane,
        })
        .chain(all.iter().filter(|s| !s.is_current).map(|s| SessionChoice {
            name: s.name.clone(),
            tabs: choices(s, None),
            offer_new_tab: true,
        }))
        .collect();
        let first_tree = self.sessions.is_none();
        let previous = self.target();
        self.sessions = Some(sessions);
        let keys = self.keys();
        if keys.is_empty() {
            return TabPickerTree::Nothing;
        }
        if first_tree {
            let current_name = current.name.as_str();
            let start = keys
                .iter()
                .position(|(s, t)| s == current_name && t.is_some())
                .or_else(|| keys.iter().position(|(s, _)| s == current_name))
                .or_else(|| keys.iter().position(|(_, t)| t.is_some()))
                .unwrap_or(0);
            self.nav.set_selected(start);
        } else {
            self.nav.reselect(&keys, previous.as_ref());
        }
        TabPickerTree::Offer
    }

    /// Selectable rows in render order, as `(session, tab id)`: `None` is that
    /// session's `+ new tab`.
    fn keys(&self) -> Vec<(String, Option<u64>)> {
        self.sessions
            .iter()
            .flatten()
            .flat_map(|s| {
                s.offer_new_tab
                    .then(|| (s.name.clone(), None))
                    .into_iter()
                    .chain(s.tabs.iter().map(|t| (s.name.clone(), Some(t.id))))
            })
            .collect()
    }

    fn navigate(&mut self, cmd: crate::client::sidebar::nav::NavKey) {
        if self.sessions.is_some() {
            let len = self.keys().len();
            self.nav.apply(cmd, len);
        }
    }

    /// What Enter would move the pane to, as `(session, tab id)` with `None`
    /// for a new tab in that session; `None` while still loading.
    pub fn target(&self) -> Option<(String, Option<u64>)> {
        self.sessions.as_ref()?;
        self.keys().get(self.nav.selected()).cloned()
    }

    pub fn render(
        &self,
        screen_cols: u16,
        screen_rows: u16,
        theme: &crate::config::theme::Theme,
    ) -> Vec<crate::client::whichkey::DrawCommand> {
        let rows: Vec<SwitchRow> = match &self.sessions {
            None => vec![SwitchRow::item("  loading...".to_string(), false)],
            Some(sessions) => {
                let selected = self.nav.selected();
                let mut idx = 0;
                let mut rows = Vec::new();
                for s in sessions {
                    rows.push(SwitchRow::Header(s.name.clone()));
                    let items = s
                        .offer_new_tab
                        .then(|| "  + new tab".to_string())
                        .into_iter()
                        .chain(
                            s.tabs
                                .iter()
                                .map(|t| format!("  {}: {}", t.position, t.name)),
                        );
                    for text in items {
                        rows.push(SwitchRow::item(text, idx == selected));
                        idx += 1;
                    }
                }
                rows
            }
        };
        render_switch_popup(" Move pane to tab ", &rows, screen_cols, screen_rows, theme)
    }
}

const POPUP_OPEN: &str = "popup open";

/// What a layout switcher lists and switches: the requester's active tab, or
/// a View. A View's layout is shared state on the local server, so both are
/// asked of a server; only the messages differ.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayoutTarget {
    Tab,
    View(crate::protocol::ViewId),
}

impl LayoutTarget {
    /// The request answered by the `LayoutList` for this target.
    pub fn list_request(self, request: u64) -> crate::protocol::ClientMessage {
        use crate::protocol::ClientMessage;
        match self {
            LayoutTarget::Tab => ClientMessage::ListLayouts { request },
            LayoutTarget::View(id) => ClientMessage::ListViewLayouts { request, id },
        }
    }

    /// The message that switches this target to the layout `name`.
    pub fn set_request(self, name: String) -> crate::protocol::ClientMessage {
        use crate::protocol::ClientMessage;
        match self {
            LayoutTarget::Tab => ClientMessage::Command(RemuxCommand::LayoutSet(name)),
            LayoutTarget::View(id) => ClientMessage::ViewSetLayout { id, name },
        }
    }
}

/// The layout switcher behind `LayoutQuickSwitch`: the layouts the active tab
/// or View can switch to, with its current one marked.
///
/// The list comes from the server ([`crate::protocol::ServerMessage::LayoutList`]),
/// because `[layouts]` is server config. Like [`TabPickerOverlay`], it is pinned
/// to the connection it asked, so the list it shows and the switch it sends
/// name the same server.
#[derive(Debug)]
pub struct LayoutSwitchOverlay {
    conn: ConnId,
    target: LayoutTarget,
    /// The id of the request this open sent. A reply carrying any other id
    /// answers an earlier open of the switcher.
    request: u64,
    /// `None` until the server answers.
    layouts: Option<Vec<String>>,
    current: String,
    /// Why `layouts` is empty, shown in place of the list.
    why_empty: Option<&'static str>,
    /// Whether a row of `layouts` is highlighted. False while `current` is not
    /// in the list (a View arranged by hand reads `custom`, which is never
    /// offered), so Enter closes the switcher instead of replacing that
    /// arrangement with a layout the user never chose.
    highlighted: bool,
    nav: crate::client::sidebar::nav::NavList,
}

impl LayoutSwitchOverlay {
    pub fn new(conn: ConnId, target: LayoutTarget, request: u64) -> Self {
        Self {
            conn,
            target,
            request,
            layouts: None,
            current: String::new(),
            why_empty: None,
            highlighted: false,
            nav: crate::client::sidebar::nav::NavList::new(),
        }
    }

    pub fn conn(&self) -> &ConnId {
        &self.conn
    }

    pub fn target(&self) -> LayoutTarget {
        self.target
    }

    /// Take the server's list if it answers this open's request on the pinned
    /// connection, and start the highlight on the current layout. Returns
    /// whether the list was taken.
    pub fn apply_from(
        &mut self,
        src: &ConnId,
        request: u64,
        layouts: Vec<String>,
        current: String,
        popup_open: bool,
    ) -> bool {
        if *src != self.conn || self.request != request {
            return false;
        }
        if popup_open {
            self.why_empty = Some(POPUP_OPEN);
        }
        let start = layouts.iter().position(|l| *l == current);
        self.highlighted = start.is_some();
        self.nav.set_selected(start.unwrap_or(0));
        self.layouts = Some(layouts);
        self.current = current;
        true
    }

    fn navigate(&mut self, cmd: crate::client::sidebar::nav::NavKey) {
        use crate::client::sidebar::nav::NavKey;
        let len = self.layouts.as_ref().map_or(0, Vec::len);
        if self.highlighted {
            self.nav.apply(cmd, len);
        } else if len > 0 {
            self.highlighted = true;
            let first = match cmd {
                NavKey::Up | NavKey::Last => len - 1,
                _ => 0,
            };
            self.nav.set_selected(first);
        }
    }

    /// The confirm action for the highlighted layout, if the list has arrived
    /// and is not empty.
    fn choice(&self) -> Option<InputAction> {
        if !self.highlighted {
            return None;
        }
        let name = self.layouts.as_ref()?.get(self.nav.selected())?;
        Some(InputAction::LayoutSwitchConfirm {
            conn: self.conn.clone(),
            target: self.target,
            name: name.clone(),
        })
    }

    /// Render the layout switcher popup as draw commands.
    pub fn render(
        &self,
        screen_cols: u16,
        screen_rows: u16,
        theme: &crate::config::theme::Theme,
    ) -> Vec<crate::client::whichkey::DrawCommand> {
        let rows: Vec<SwitchRow> = match &self.layouts {
            None => vec![SwitchRow::item("  ...".to_string(), false)],
            Some(layouts) if layouts.is_empty() => {
                let text = match self.why_empty {
                    Some(why) => format!("  no layouts: {why}"),
                    None => "  no layouts".to_string(),
                };
                vec![SwitchRow::item(text, false)]
            }
            Some(layouts) => {
                // Not one of `layouts`, so no key can highlight it.
                let unlisted = (!self.current.is_empty() && !layouts.contains(&self.current))
                    .then(|| SwitchRow::item(format!("* {} (current)", self.current), false));
                unlisted
                    .into_iter()
                    .chain(layouts.iter().enumerate().map(|(i, name)| {
                        let marker = if *name == self.current { "* " } else { "  " };
                        let selected = self.highlighted && i == self.nav.selected();
                        SwitchRow::item(format!("{marker}{name}"), selected)
                    }))
                    .collect()
            }
        };
        render_switch_popup(" Switch Layout ", &rows, screen_cols, screen_rows, theme)
    }
}

/// One row of a quick-switch popup.
#[derive(Debug, Clone)]
pub enum SwitchRow {
    /// A labeled group separator, drawn as a rule.
    Header(String),
    /// A list row. `marker` recolours one character of `text`, by char index;
    /// `bg` replaces the popup background on an unselected row.
    Item {
        text: String,
        selected: bool,
        marker: Option<(usize, crossterm::style::Color)>,
        bg: Option<crossterm::style::Color>,
    },
}

impl SwitchRow {
    fn item(text: String, selected: bool) -> Self {
        SwitchRow::Item {
            text,
            selected,
            marker: None,
            bg: None,
        }
    }
}

/// The first of `rows` to draw when only `visible` of them fit. The selected
/// row is always drawn, because the list's keys can move the selection past
/// the bottom of the box, and Enter acts on a row the user cannot see. It is
/// drawn as low as it can go, so the rows above it, its group's header among
/// them, stay in view whenever they fit.
fn switch_popup_window(rows: &[SwitchRow], visible: usize) -> usize {
    if visible == 0 || rows.len() <= visible {
        return 0;
    }
    let selected = rows
        .iter()
        .position(|r| matches!(r, SwitchRow::Item { selected: true, .. }))
        .unwrap_or(0);
    (selected + 1).saturating_sub(visible)
}

/// Lay out a quick-switch popup: a titled box centred on the screen, one line
/// per row, the selected row in the popup's inverted colours.
///
/// The session and agent switchers both draw through this, so they look and
/// clip the same way.
pub fn render_switch_popup(
    title: &str,
    rows: &[SwitchRow],
    screen_cols: u16,
    screen_rows: u16,
    theme: &crate::config::theme::Theme,
) -> Vec<crate::client::whichkey::DrawCommand> {
    use crate::client::whichkey::DrawCommand;
    let mut commands = Vec::new();

    let popup_width = 40u16.min(screen_cols);
    let popup_height = ((rows.len() + 2) as u16).min(screen_rows);
    let start_x = (screen_cols.saturating_sub(popup_width)) / 2;
    let start_y = (screen_rows.saturating_sub(popup_height)) / 2;

    let fg = theme.whichkey_fg;
    let bg = theme.whichkey_bg;
    let sel_fg = theme.whichkey_bg;
    let sel_bg = theme.whichkey_fg;
    let border_fg = theme.separator_fg;
    let inner_width = (popup_width - 2) as usize;

    // Fill background
    for row in 0..popup_height {
        commands.push(DrawCommand {
            x: start_x,
            y: start_y + row,
            text: " ".repeat(popup_width as usize),
            fg,
            bg,
        });
    }

    // Top border with title
    let border_len = inner_width.saturating_sub(title.len());
    let left_b = border_len / 2;
    let right_b = border_len - left_b;
    commands.push(DrawCommand {
        x: start_x,
        y: start_y,
        text: box_top_line_titled(left_b, title, right_b),
        fg: border_fg,
        bg,
    });

    let first = switch_popup_window(rows, popup_height.saturating_sub(2) as usize);
    for (i, row) in rows.iter().skip(first).enumerate() {
        // The screen row under the top border.
        let row_offset = 1 + i as u16;
        // Stop at/below the bottom border.
        if row_offset >= popup_height.saturating_sub(1) {
            break;
        }
        let y = start_y + row_offset;
        let (text, row_fg, row_bg, marker) = match row {
            SwitchRow::Header(label) => {
                let label = format!("{BOX_HORIZONTAL} {label} ");
                let label_chars = label.chars().count();
                let text = if label_chars >= inner_width {
                    label.chars().take(inner_width).collect::<String>()
                } else {
                    format!(
                        "{label}{}",
                        BOX_HORIZONTAL.to_string().repeat(inner_width - label_chars)
                    )
                };
                (text, border_fg, bg, None)
            }
            SwitchRow::Item {
                text,
                selected,
                marker,
                bg: row_bg,
            } => {
                // Padded by CHARACTERS, so a row holding a multi-byte glyph
                // still fills the box exactly.
                let chars = text.chars().count();
                let padded = if chars >= inner_width {
                    text.chars().take(inner_width).collect::<String>()
                } else {
                    format!("{text}{}", " ".repeat(inner_width - chars))
                };
                let (row_fg, row_bg) = if *selected {
                    (sel_fg, sel_bg)
                } else {
                    (fg, row_bg.unwrap_or(bg))
                };
                (padded, row_fg, row_bg, *marker)
            }
        };
        commands.push(DrawCommand {
            x: start_x,
            y,
            text: BOX_VERTICAL.to_string(),
            fg: border_fg,
            bg,
        });
        commands.push(DrawCommand {
            x: start_x + 1,
            y,
            text: text.clone(),
            fg: row_fg,
            bg: row_bg,
        });
        if let Some((at, color)) = marker {
            if let Some(ch) = text.chars().nth(at) {
                commands.push(DrawCommand {
                    x: start_x + 1 + at as u16,
                    y,
                    text: ch.to_string(),
                    fg: color,
                    bg: row_bg,
                });
            }
        }
        commands.push(DrawCommand {
            x: start_x + 1 + inner_width as u16,
            y,
            text: BOX_VERTICAL.to_string(),
            fg: border_fg,
            bg,
        });
    }

    // Bottom border
    commands.push(DrawCommand {
        x: start_x,
        y: start_y + popup_height.saturating_sub(1),
        text: box_bottom_line(inner_width),
        fg: border_fg,
        bg,
    });

    commands
}

impl InputHandler {
    /// Create a new `InputHandler` with the given keybinding tree, leader key,
    /// and modifier shortcut bindings.
    pub fn new(
        keybinding_tree: KeybindingTree,
        leader_key: KeyEvent,
        shortcut_bindings: ShortcutBindings,
        session_manager_bindings: SessionManagerBindings,
    ) -> Self {
        Self {
            mode: Mode::Normal,
            leader_key,
            keybinding_state: KeybindingState::new(),
            keybinding_tree,
            visual_state: None,
            pending_g: false,
            rename_overlay: None,
            shortcut_bindings,
            session_manager_bindings,
            view_expansion: HashSet::new(),
            command_palette: None,
            search_state: None,
            session_manager: None,
            application_cursor_keys: false,
            bracketed_paste: true,
            folder_select: None,
            session_switch: None,
            agent_switch: None,
            view_picker: None,
            tab_picker: None,
            layout_switch: None,
            layout_request: 0,
            pending_editor_open: false,
            context_menu: None,
            rename_explicit: None,
            mirror: false,
            view_notice: None,
        }
    }

    /// Whether mirrored input reaches every pane now: armed, in Normal mode,
    /// with no overlay holding the keyboard. Outside that, a paste is for the
    /// overlay's mode or the focused pane, exactly as with mirror off.
    pub fn mirror_reaches_panes(&self) -> bool {
        self.mirror
            && self.mode == Mode::Normal
            && self.rename_overlay.is_none()
            && self.command_palette.is_none()
            && self.session_manager.is_none()
            && self.folder_select.is_none()
            && self.session_switch.is_none()
            && self.agent_switch.is_none()
            && self.view_picker.is_none()
            && self.tab_picker.is_none()
            && self.layout_switch.is_none()
            && self.context_menu.is_none()
    }

    /// Open the layout switcher for `target`, pinned to `conn`, and return the
    /// request to send `conn` for its list.
    pub fn open_layout_switch(
        &mut self,
        conn: ConnId,
        target: LayoutTarget,
    ) -> crate::protocol::ClientMessage {
        self.layout_request += 1;
        self.layout_switch = Some(LayoutSwitchOverlay::new(conn, target, self.layout_request));
        target.list_request(self.layout_request)
    }

    /// The current keybinding for `action`, as shown in the context menu: a
    /// modifier shortcut if one runs it, else the leader and the key path of
    /// the first leaf that does.
    pub fn binding_hint(&self, action: &str) -> Option<String> {
        if let Some(shortcut) = self.shortcut_bindings.notation_for(action) {
            return Some(shortcut);
        }
        let path = self.keybinding_tree.path_for(action)?;
        let leader = crate::config::keybindings::format_key_notation(
            &crate::config::keybindings::NormalizedKeyEvent::from(&self.leader_key),
        );
        let keys: Vec<String> = path.iter().map(TreeKey::to_string).collect();
        Some(format!("{leader} {}", keys.join(" ")))
    }

    /// Create a new `InputHandler` with defaults (Ctrl-a as leader, default
    /// keybinding tree).
    pub fn with_defaults() -> Self {
        use crossterm::event::{KeyEventKind, KeyEventState};
        let leader = KeyEvent::new_with_kind_and_state(
            KeyCode::Char('a'),
            KeyModifiers::CONTROL,
            KeyEventKind::Press,
            KeyEventState::NONE,
        );
        Self::new(
            KeybindingTree::default(),
            leader,
            ShortcutBindings::default(),
            SessionManagerBindings::default(),
        )
    }

    /// Swap in a freshly-built keybinding configuration (used by config
    /// hot-reload). Replaces the keybinding tree, leader key, and modifier
    /// shortcut bindings, and resets any in-progress Command-mode chord so a
    /// stale path can't misfire against the new tree.
    pub fn reload_keybindings(
        &mut self,
        keybinding_tree: KeybindingTree,
        leader_key: KeyEvent,
        shortcut_bindings: ShortcutBindings,
        session_manager_bindings: SessionManagerBindings,
    ) {
        self.keybinding_tree = keybinding_tree;
        self.leader_key = leader_key;
        self.shortcut_bindings = shortcut_bindings;
        self.session_manager_bindings = session_manager_bindings;
        self.keybinding_state.reset();
    }

    /// Construct a session-manager overlay state with the effective chord
    /// bindings injected. Used by every site that opens the overlay so user
    /// chord overrides consistently apply.
    pub(crate) fn new_session_manager(
        &self,
    ) -> crate::client::session_manager::SessionManagerState {
        let mut sm = crate::client::session_manager::SessionManagerState::new();
        sm.set_bindings(self.session_manager_bindings.clone());
        sm.model.restore_view_expansion(&self.view_expansion);
        sm
    }

    /// Process a key event and return the appropriate action.
    pub fn handle_key(&mut self, key: KeyEvent) -> InputAction {
        log::debug!(
            "input: handle_key code={:?} modifiers={:?} mode={:?}",
            key.code,
            key.modifiers,
            self.mode
        );
        // If the session switch overlay is active, capture keystrokes for it.
        if self.session_switch.is_some() {
            return self.handle_session_switch_key(key);
        }
        if self.agent_switch.is_some() {
            return self.handle_agent_switch_key(key);
        }

        if self.tab_picker.is_some() {
            return self.handle_tab_picker_key(key);
        }
        if self.layout_switch.is_some() {
            return self.handle_layout_switch_key(key);
        }

        // If the view picker overlay is active, capture keystrokes for it.
        if self.view_picker.is_some() {
            return self.handle_view_picker_key(key);
        }

        // If the folder select overlay is active, capture keystrokes for it.
        if self.folder_select.is_some() {
            return self.handle_folder_select_key(key);
        }

        // If the rename overlay is active, capture keystrokes for it.
        if self.rename_overlay.is_some() {
            return self.handle_rename_overlay_key(key);
        }

        match self.mode {
            Mode::Normal => self.handle_normal_key(key),
            Mode::Command => self.handle_command_key(key),
            Mode::Visual => self.handle_visual_key(key),
            Mode::CommandPalette => self.handle_command_palette_key(key),
            Mode::Search => self.handle_search_key(key),
            Mode::SessionManager => {
                let action = self.handle_session_manager_key(key);
                if let Some(sm) = &self.session_manager {
                    self.view_expansion = sm.model.view_expansion();
                }
                action
            }
        }
    }

    /// Initialize visual mode with the given scrollback dimensions.
    pub fn enter_visual_mode(&mut self, visible_rows: usize, total_lines: usize) {
        self.enter_visual_mode_with_cols(visible_rows, total_lines, 80);
    }

    /// Initialize visual mode with explicit column count.
    pub fn enter_visual_mode_with_cols(
        &mut self,
        visible_rows: usize,
        total_lines: usize,
        visible_cols: usize,
    ) {
        self.mode = Mode::Visual;
        self.visual_state = Some(VisualState::with_cols(
            visible_rows,
            total_lines,
            visible_cols,
        ));
        self.pending_g = false;
    }

    // -----------------------------------------------------------------------
    // Normal mode
    // -----------------------------------------------------------------------

    fn handle_normal_key(&mut self, key: KeyEvent) -> InputAction {
        // Check modifier shortcut bindings first.
        // Clone the action to release the immutable borrow on self before
        // calling methods that require &mut self.
        if let Some(action) = self.shortcut_bindings.lookup(&key).cloned() {
            match action {
                InterceptAction::Command(ref actions) => {
                    // Execute command chain, staying in Normal mode.
                    return self.execute_shortcut_commands(actions);
                }
                InterceptAction::GroupPrefix(ref path) => {
                    // Enter Command mode at the specified group.
                    self.mode = Mode::Command;
                    self.keybinding_state.set_path(path);
                    if let Some(children) = self.keybinding_tree.children_at(path) {
                        let label = match self.keybinding_tree.lookup(path) {
                            Some(KeyNode::Group { label, .. }) => label.clone(),
                            _ => "Remux".to_string(),
                        };
                        return InputAction::ShowWhichKey {
                            label,
                            entries: children,
                            shortcuts: self.shortcut_bindings.entries(),
                        };
                    }
                    return InputAction::ModeChanged(Mode::Command);
                }
            }
        }

        // Check for leader key -- enter Command mode.
        if self.is_leader_key(&key) {
            self.mode = Mode::Command;
            // Show root-level which-key popup immediately.
            if let Some(children) = self.keybinding_tree.children_at(&[]) {
                return InputAction::ShowWhichKey {
                    label: "Remux".to_string(),
                    entries: children,
                    shortcuts: self.shortcut_bindings.entries(),
                };
            }
            return InputAction::ModeChanged(Mode::Command);
        }

        // After the shortcut and leader tests, so that remux's own bindings
        // keep running as commands while mirroring. `Alt+x` arrives as one key
        // with the ALT modifier, not as `Esc`, so it is still mirrored.
        if self.mirror && key.code == KeyCode::Esc && key.modifiers.is_empty() {
            return InputAction::MirrorExit;
        }

        // All other keys are forwarded to the PTY.
        match key_event_to_bytes(&key, self.application_cursor_keys) {
            Some(bytes) => InputAction::SendToPty(bytes),
            Option::None => InputAction::None,
        }
    }

    /// Execute a shortcut command chain. Unlike `execute_action_chain`, this
    /// keeps the mode as Normal and doesn't interact with the keybinding tree
    /// state.
    fn execute_shortcut_commands(&mut self, actions: &[String]) -> InputAction {
        // Intercept mode-changing shortcuts before parsing to RemuxCommand.
        if actions.len() == 1 && actions[0] == "OpenSessionManager" {
            self.mode = Mode::SessionManager;
            self.session_manager = Some(self.new_session_manager());
            return InputAction::SessionManagerOpen;
        }

        // "Last session" toggle is client-side: never forward to the server.
        if actions.len() == 1 && actions[0] == "SessionSwitchLast" {
            return InputAction::SessionSwitchLast;
        }

        let mut commands: Vec<RemuxCommand> = Vec::new();
        for action_str in actions {
            match resolve_action(action_str) {
                // A client-only shortcut (e.g. Alt-s -> SessionQuickSwitch)
                // opens its overlay and ends the chain, exactly as it would
                // from a keybinding leaf or the palette.
                Some(Action::Client(client)) => return self.begin_client_action(client),
                Some(Action::Server(cmd)) => commands.push(cmd),
                None => log::error!("Failed to parse shortcut action: {}", action_str),
            }
        }
        match commands.len() {
            0 => InputAction::None,
            1 => InputAction::Execute(commands.remove(0)),
            _ => InputAction::ExecuteChain(commands),
        }
    }

    /// Check if a key event matches the configured leader key.
    fn is_leader_key(&self, key: &KeyEvent) -> bool {
        key.code == self.leader_key.code && key.modifiers == self.leader_key.modifiers
    }

    /// Whether any overlay is currently capturing keystrokes.
    ///
    /// These sit ON TOP of the mode (a rename prompt or the switcher runs with
    /// `mode == Normal`), so a mode check alone does not see them. The sidebar
    /// key routing asks this before claiming a key: an open overlay owns the
    /// keyboard first.
    pub fn has_overlay(&self) -> bool {
        self.rename_overlay.is_some()
            || self.command_palette.is_some()
            || self.search_state.is_some()
            || self.session_manager.is_some()
            || self.folder_select.is_some()
            || self.session_switch.is_some()
            || self.agent_switch.is_some()
            || self.view_picker.is_some()
            || self.tab_picker.is_some()
            || self.layout_switch.is_some()
    }

    /// Whether this key is a way into command mode: the configured leader, or a
    /// shortcut bound to a group prefix (`"Alt-p" = "@p"`).
    ///
    /// A focused sidebar owns the keyboard, but never these: swallowing one
    /// would make command mode unreachable from inside a panel. A group prefix
    /// is a second entrance to the same place, so it earns the same exemption.
    pub fn is_prefix_key(&self, key: &KeyEvent) -> bool {
        if self.is_leader_key(key) {
            return true;
        }
        self.mode == Mode::Normal
            && matches!(
                self.shortcut_bindings.lookup(key),
                Some(InterceptAction::GroupPrefix(_))
            )
    }

    /// Whether this key resolves to one of the sidebar `ClientAction`s.
    ///
    /// The same exemption `resolves_to_pane_focus` earns, for the same reason:
    /// a focused sidebar that swallowed `SidebarCycle` would make the sidebar
    /// commands unreachable from precisely the place they are most useful.
    pub fn resolves_to_sidebar_action(&self, key: &KeyEvent) -> bool {
        if self.mode != Mode::Normal {
            return false;
        }
        let Some(InterceptAction::Command(actions)) = self.shortcut_bindings.lookup(key) else {
            return false;
        };
        actions.iter().any(|a| {
            matches!(
                resolve_action(a),
                Some(Action::Client(
                    ClientAction::SidebarToggleLeft
                        | ClientAction::SidebarToggleRight
                        | ClientAction::SidebarToggleBottom
                        | ClientAction::SidebarFocusLeft
                        | ClientAction::SidebarFocusRight
                        | ClientAction::SidebarFocusBottom
                        | ClientAction::SidebarCycle
                ))
            )
        })
    }

    /// Whether this key resolves to a `Resize*` command in the current mode.
    ///
    /// A focused sidebar RE-TARGETS these rather than swallowing them: the
    /// resize adjusts the sidebar's own size or its focused panel's weight
    /// (`chrome::intercept_resize`), which is the only way to adjust either.
    /// Swallowing them would make a sidebar's own size unadjustable from the
    /// one place the user is looking at it.
    ///
    /// Nothing leaks: `intercept_resize` consumes every `Resize*` while a
    /// sidebar has focus, including one clamped to a no-op.
    ///
    /// EVERY action in the chain must be a `Resize*`, for the same reason
    /// `resolves_to_pane_focus` demands it: the exemption passes the whole key
    /// through, so a mixed chain would forward its other half to the server
    /// while a panel has the keyboard.
    pub fn resolves_to_resize(&self, key: &KeyEvent) -> bool {
        if self.mode != Mode::Normal {
            return false;
        }
        let Some(InterceptAction::Command(actions)) = self.shortcut_bindings.lookup(key) else {
            return false;
        };
        !actions.is_empty()
            && actions.iter().all(|a| {
                matches!(
                    resolve_action(a),
                    Some(Action::Server(
                        RemuxCommand::ResizeLeft(_)
                            | RemuxCommand::ResizeRight(_)
                            | RemuxCommand::ResizeUp(_)
                            | RemuxCommand::ResizeDown(_)
                    ))
                )
            })
    }

    /// Whether this key resolves to a `PaneFocus*` command in the current mode.
    ///
    /// Directional keys are the one command a focused sidebar does not take:
    /// they are how the user gets back out, and `intercept_focus` decides what
    /// they mean. Non-mutating, so it can be asked before `handle_key`.
    ///
    /// EVERY action in the chain must be a `PaneFocus*`, not just one of them:
    /// the exemption passes the whole key through to `ExecuteChain`, so a mixed
    /// chain like `"PaneFocusLeft; PaneKill"` would forward `PaneKill` to the
    /// server while a panel has the keyboard. A mixed chain goes to the plugin
    /// instead, like any other key.
    pub fn resolves_to_pane_focus(&self, key: &KeyEvent) -> bool {
        if self.mode != Mode::Normal {
            return false;
        }
        let Some(InterceptAction::Command(actions)) = self.shortcut_bindings.lookup(key) else {
            return false;
        };
        !actions.is_empty()
            && actions.iter().all(|a| {
                matches!(
                    resolve_action(a),
                    Some(Action::Server(
                        RemuxCommand::PaneFocusLeft
                            | RemuxCommand::PaneFocusRight
                            | RemuxCommand::PaneFocusUp
                            | RemuxCommand::PaneFocusDown
                    ))
                )
            })
    }

    // -----------------------------------------------------------------------
    // Command mode
    // -----------------------------------------------------------------------

    fn handle_command_key(&mut self, key: KeyEvent) -> InputAction {
        // Escape always returns to Normal from any tree depth.
        if key.code == KeyCode::Esc {
            self.keybinding_state.reset();
            self.mode = Mode::Normal;
            return InputAction::ModeChanged(Mode::Normal);
        }

        let tree_key = match TreeKey::from_key_event(&key) {
            Some(tree_key) => tree_key,
            None => {
                // Check if this is the leader key at root (leader-leader normal mode).
                if self.keybinding_state.is_at_root() && self.is_leader_key(&key) {
                    // Look up leader-leader binding in tree.
                    // The tree should have a binding for the leader character.
                    // Fall through to the tree lookup below if it's a char key.
                    if let KeyCode::Char(c) = key.code {
                        // Let it go through normal tree lookup path with modifiers stripped
                        // But leader-leader is handled via the tree binding
                        self.keybinding_state.push(TreeKey::Char(c));
                        let path = self.keybinding_state.path().to_vec();
                        return self.resolve_tree_path(&path);
                    }
                }
                return InputAction::None;
            }
        };

        self.keybinding_state.push(tree_key);
        let path = self.keybinding_state.path().to_vec();

        self.resolve_tree_path(&path)
    }

    /// Resolve a keybinding tree path and return the appropriate action.
    fn resolve_tree_path(&mut self, path: &[TreeKey]) -> InputAction {
        match self.keybinding_tree.lookup(path) {
            Some(KeyNode::Leaf { action, .. }) => {
                let actions = action.clone();
                // If the parent group is sticky, stay in the menu after
                // executing: drop the state back to the parent group path so
                // the next key resolves against the same submenu again.
                let parent: Vec<TreeKey> = path[..path.len().saturating_sub(1)].to_vec();
                let parent_sticky = matches!(
                    self.keybinding_tree.lookup(&parent),
                    Some(KeyNode::Group { sticky: true, .. })
                );
                if parent_sticky {
                    self.keybinding_state.set_path(&parent);
                    let inner = self.execute_action_chain(&actions);
                    // Only a single plain command (the normal resize case) keeps
                    // the menu open. Any other outcome (chain, overlay-opening
                    // action, mode change) is returned as-is.
                    if let InputAction::Execute(command) = inner {
                        let label = match self.keybinding_tree.lookup(&parent) {
                            Some(KeyNode::Group { label, .. }) => label.clone(),
                            _ => String::new(),
                        };
                        let entries = self
                            .keybinding_tree
                            .children_at(&parent)
                            .unwrap_or_default();
                        return InputAction::ExecuteAndShowWhichKey {
                            command,
                            label,
                            entries,
                            shortcuts: Vec::new(),
                        };
                    }
                    inner
                } else {
                    self.keybinding_state.reset();
                    self.execute_action_chain(&actions)
                }
            }
            Some(KeyNode::Group { label, .. }) => {
                // We have entered a group -- show which-key popup.
                if let Some(children) = self.keybinding_tree.children_at(path) {
                    // Nested sub-group page: show only this group's keys. The
                    // global Alt shortcuts belong on the main menu, not here.
                    InputAction::ShowWhichKey {
                        label: label.clone(),
                        entries: children,
                        shortcuts: Vec::new(),
                    }
                } else {
                    InputAction::None
                }
            }
            Option::None => {
                // No binding for this key: abort the chord back to Normal so the next
                // key is a normal keystroke rather than being swallowed as another
                // failed chord. (ModeChanged(Normal) also hides the which-key popup.)
                self.keybinding_state.reset();
                self.mode = Mode::Normal;
                InputAction::ModeChanged(Mode::Normal)
            }
        }
    }

    // -----------------------------------------------------------------------
    // Action chain execution
    // -----------------------------------------------------------------------

    /// Perform a client-only action: the single place that turns a
    /// [`ClientAction`] into the overlay/mode state it needs plus the
    /// `InputAction` the main loop acts on.
    ///
    /// Every path that can name an action -- a keybinding leaf, an Alt
    /// shortcut, the command palette -- funnels through here, so every client
    /// action behaves identically however it is reached.
    fn begin_client_action(&mut self, action: ClientAction) -> InputAction {
        match action {
            ClientAction::CommandPaletteOpen => {
                self.mode = Mode::CommandPalette;
                self.command_palette = Some(CommandPaletteState::new());
                InputAction::CommandPaletteOpen
            }
            ClientAction::SessionQuickSwitch => {
                self.mode = Mode::Command;
                self.session_switch = Some(SessionSwitchOverlay::new());
                InputAction::SessionSwitchOpen
            }
            // The overlay itself is built by the event loop, which holds the
            // agent lists and the theme it is seeded from.
            ClientAction::AgentQuickSwitch => {
                self.mode = Mode::Command;
                InputAction::AgentSwitchOpen
            }
            ClientAction::PaneMoveToTab => {
                self.mode = Mode::Command;
                InputAction::TabPickerOpen
            }
            ClientAction::LayoutQuickSwitch => {
                self.mode = Mode::Command;
                InputAction::LayoutSwitchOpen
            }
            ClientAction::ViewNew => {
                // Prompt for a name via the rename overlay; the confirm maps to
                // InputAction::NewView(name), handled in the main loop.
                self.mode = Mode::Normal;
                self.rename_explicit = None;
                self.rename_overlay = Some(RenameOverlay {
                    buffer: String::new(),
                    cursor: 0,
                    target: RenameTarget::NewView,
                });
                InputAction::ActivateRenameOverlay
            }
            ClientAction::ViewAddPane => {
                self.mode = Mode::Normal;
                InputAction::ViewAddPaneOpen
            }
            ClientAction::ViewRename => {
                // Prompt for a new name via the rename overlay (empty buffer;
                // reuses the NewView/CreateFolder text sub-mode). Confirm maps to
                // InputAction::ViewRename(name), applied to the active view in the
                // main loop.
                self.mode = Mode::Normal;
                self.rename_explicit = None;
                self.rename_overlay = Some(RenameOverlay {
                    buffer: String::new(),
                    cursor: 0,
                    target: RenameTarget::ViewRename,
                });
                InputAction::ActivateRenameOverlay
            }
            ClientAction::ViewRemovePane => {
                self.mode = Mode::Normal;
                InputAction::ViewRemovePane
            }
            ClientAction::ViewGotoTab => {
                self.mode = Mode::Normal;
                InputAction::ViewGotoTab
            }
            ClientAction::ViewLayoutNext => {
                self.mode = Mode::Normal;
                InputAction::ViewLayoutNext
            }
            ClientAction::ViewClose => {
                self.mode = Mode::Normal;
                InputAction::ViewClose
            }
            ClientAction::ViewDelete => {
                self.mode = Mode::Normal;
                InputAction::ViewDelete
            }
            // Every sidebar action drops back to Normal first, exactly as the
            // `View*` actions above do. Until the `b` which-key group existed
            // these were only ever reached from a Normal-mode Alt shortcut, so
            // the mode reset was invisible; reached from the command tree
            // without it, the client would toggle the sidebar and then sit in
            // Command mode swallowing the next keystroke. `EnterNormal` cannot
            // patch this from the binding side -- `execute_action_chain`
            // returns at the first client action, so a trailing `EnterNormal`
            // in the chain never runs.
            ClientAction::SidebarToggleLeft => {
                self.mode = Mode::Normal;
                InputAction::Sidebar(SidebarIntent::Toggle(SidebarEdge::Left))
            }
            ClientAction::SidebarToggleRight => {
                self.mode = Mode::Normal;
                InputAction::Sidebar(SidebarIntent::Toggle(SidebarEdge::Right))
            }
            ClientAction::SidebarToggleBottom => {
                self.mode = Mode::Normal;
                InputAction::Sidebar(SidebarIntent::Toggle(SidebarEdge::Bottom))
            }
            ClientAction::SidebarFocusLeft => {
                self.mode = Mode::Normal;
                InputAction::Sidebar(SidebarIntent::Focus(SidebarEdge::Left))
            }
            ClientAction::SidebarFocusRight => {
                self.mode = Mode::Normal;
                InputAction::Sidebar(SidebarIntent::Focus(SidebarEdge::Right))
            }
            ClientAction::SidebarFocusBottom => {
                self.mode = Mode::Normal;
                InputAction::Sidebar(SidebarIntent::Focus(SidebarEdge::Bottom))
            }
            ClientAction::SidebarCycle => {
                self.mode = Mode::Normal;
                InputAction::Sidebar(SidebarIntent::Cycle)
            }
            ClientAction::Redraw => {
                self.mode = Mode::Normal;
                InputAction::Redraw
            }
            ClientAction::MirrorToggle => {
                self.mode = Mode::Normal;
                InputAction::MirrorToggle
            }
        }
    }

    /// Enter Visual mode exactly as the `EnterVisualMode` binding does.
    pub fn begin_visual_mode(&mut self) -> InputAction {
        self.execute_action_chain(&["EnterVisualMode".to_string()])
    }

    /// Execute an action chain. Parses each action string, handles mode
    /// transitions, and returns the appropriate InputAction.
    fn execute_action_chain(&mut self, actions: &[String]) -> InputAction {
        if actions.is_empty() {
            return InputAction::None;
        }

        let mut commands: Vec<RemuxCommand> = Vec::new();
        let mut final_action: Option<InputAction> = None;

        for action_str in actions {
            match resolve_action(action_str) {
                // Client-only actions never map to a RemuxCommand and are
                // never forwarded to the server; they open an overlay or edit
                // client-side view state, and end the chain there.
                Some(Action::Client(client)) => return self.begin_client_action(client),
                Some(Action::Server(cmd)) => {
                    match &cmd {
                        RemuxCommand::EnterNormal => {
                            self.mode = Mode::Normal;
                            final_action = Some(InputAction::ModeChanged(Mode::Normal));
                        }
                        RemuxCommand::EnterCommandMode => {
                            self.mode = Mode::Command;
                            // No ModeChanged emitted -- we're already conceptually in command
                        }
                        RemuxCommand::EnterVisualMode => {
                            self.mode = Mode::Visual;
                            self.visual_state = Some(VisualState::with_cols(24, 1000, 80));
                            final_action = Some(InputAction::ModeChanged(Mode::Visual));
                        }
                        RemuxCommand::EnterSearchMode => {
                            self.mode = Mode::Search;
                            self.search_state = Some(SearchState::new());
                            final_action = Some(InputAction::ModeChanged(Mode::Search));
                        }
                        RemuxCommand::OpenSessionManager => {
                            self.mode = Mode::SessionManager;
                            self.session_manager = Some(self.new_session_manager());
                            return InputAction::SessionManagerOpen;
                        }
                        RemuxCommand::RemoteConnect(dest) => {
                            // Open the session manager (same as OpenSessionManager),
                            // then request the connect via a dedicated action.
                            self.mode = Mode::SessionManager;
                            self.session_manager = Some(self.new_session_manager());
                            return InputAction::RemoteConnect(dest.clone());
                        }
                        RemuxCommand::RemoteDisconnect(name) => {
                            // Unlike `RemoteConnect`, this does NOT open the
                            // session manager: connecting exists to make a
                            // remote's sessions browsable, and there is nothing
                            // to browse on one just closed.
                            return InputAction::RemoteDisconnect(name.clone());
                        }
                        RemuxCommand::SessionMoveToFolder => {
                            return InputAction::FolderSelectOpen;
                        }
                        RemuxCommand::SessionSwitchLast => {
                            // Client-side toggle to the previous session.
                            return InputAction::SessionSwitchLast;
                        }
                        RemuxCommand::PaneRename(_) => {
                            // Activate rename overlay instead of executing directly.
                            self.rename_explicit = None;
                            self.rename_overlay = Some(RenameOverlay {
                                buffer: String::new(),
                                cursor: 0,
                                target: RenameTarget::Pane,
                            });
                            return InputAction::ActivateRenameOverlay;
                        }
                        RemuxCommand::TabRename(_) => {
                            // Activate rename overlay instead of executing directly.
                            self.rename_explicit = None;
                            self.rename_overlay = Some(RenameOverlay {
                                buffer: String::new(),
                                cursor: 0,
                                target: RenameTarget::Tab,
                            });
                            return InputAction::ActivateRenameOverlay;
                        }
                        RemuxCommand::SessionRename(_) => {
                            // Activate rename overlay instead of executing directly.
                            self.rename_explicit = None;
                            self.rename_overlay = Some(RenameOverlay {
                                buffer: String::new(),
                                cursor: 0,
                                target: RenameTarget::Session,
                            });
                            return InputAction::ActivateRenameOverlay;
                        }
                        RemuxCommand::SessionNew { .. } => {
                            // Activate rename overlay to prompt for session name.
                            self.rename_explicit = None;
                            self.rename_overlay = Some(RenameOverlay {
                                buffer: String::new(),
                                cursor: 0,
                                target: RenameTarget::NewSession,
                            });
                            return InputAction::ActivateRenameOverlay;
                        }
                        _ => {
                            commands.push(cmd);
                        }
                    }
                }
                None => {
                    log::error!("Failed to parse action: {}", action_str);
                }
            }
        }

        // After chain completion, if no EnterNormal was in the chain,
        // stay in Command mode but reset tree to root.
        // (keybinding_state was already reset above)

        // If we have a mode-change as final action and commands to execute,
        // we need to return the chain.
        if let Some(mode_action) = final_action {
            if commands.is_empty() {
                return mode_action;
            }
            // Add the mode transition to the command list for the caller to handle.
            // Return ExecuteChain with all commands, the caller handles mode change
            // by checking the last ModeChanged we set on self.mode.
            // Actually, we return the chain and the caller sees self.mode changed.
            if commands.len() == 1 {
                return InputAction::Execute(commands.remove(0));
            }
            return InputAction::ExecuteChain(commands);
        }

        match commands.len() {
            0 => InputAction::None,
            1 => InputAction::Execute(commands.remove(0)),
            _ => InputAction::ExecuteChain(commands),
        }
    }

    // -----------------------------------------------------------------------
    // Visual mode
    // -----------------------------------------------------------------------

    fn handle_visual_key(&mut self, key: KeyEvent) -> InputAction {
        // Escape returns to Normal mode.
        if key.code == KeyCode::Esc {
            self.mode = Mode::Normal;
            self.keybinding_state.reset();
            if let Some(vs) = self.visual_state.as_mut() {
                vs.reset();
            }
            self.visual_state = None;
            // Clear any search state carried in from a search-to-visual
            // transition so its match highlights/prompt don't linger in
            // Normal mode.
            self.search_state = None;
            self.pending_g = false;
            return InputAction::ModeChanged(Mode::Normal);
        }

        // Handle Ctrl-d / Ctrl-u for half-page scroll.
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            if let KeyCode::Char(c) = key.code {
                match c {
                    'd' => {
                        if let Some(vs) = self.visual_state.as_mut() {
                            vs.half_page_down();
                            return InputAction::VisualScroll {
                                offset: vs.scroll_offset,
                            };
                        }
                    }
                    'u' => {
                        if let Some(vs) = self.visual_state.as_mut() {
                            vs.half_page_up();
                            return InputAction::VisualScroll {
                                offset: vs.scroll_offset,
                            };
                        }
                    }
                    _ => {}
                }
                return InputAction::None;
            }
        }

        let ch = match key.code {
            KeyCode::Char(c) => c,
            _ => return InputAction::None,
        };

        // Handle 'gg' motion.
        if self.pending_g {
            self.pending_g = false;
            if ch == 'g' {
                if let Some(vs) = self.visual_state.as_mut() {
                    vs.jump_to_top();
                    return InputAction::VisualScroll {
                        offset: vs.scroll_offset,
                    };
                }
            }
            return InputAction::None;
        }

        match ch {
            'h' => {
                if let Some(vs) = self.visual_state.as_mut() {
                    vs.cursor_left();
                    return InputAction::VisualScroll {
                        offset: vs.scroll_offset,
                    };
                }
            }
            'l' => {
                if let Some(vs) = self.visual_state.as_mut() {
                    let max_col = vs.visible_cols;
                    vs.cursor_right(max_col);
                    return InputAction::VisualScroll {
                        offset: vs.scroll_offset,
                    };
                }
            }
            'j' => {
                if let Some(vs) = self.visual_state.as_mut() {
                    vs.cursor_down();
                    return InputAction::VisualScroll {
                        offset: vs.scroll_offset,
                    };
                }
            }
            'k' => {
                if let Some(vs) = self.visual_state.as_mut() {
                    vs.cursor_up();
                    return InputAction::VisualScroll {
                        offset: vs.scroll_offset,
                    };
                }
            }
            'G' => {
                if let Some(vs) = self.visual_state.as_mut() {
                    vs.jump_to_bottom();
                    return InputAction::VisualScroll {
                        offset: vs.scroll_offset,
                    };
                }
            }
            'g' => {
                self.pending_g = true;
                return InputAction::None;
            }
            'v' | ' ' => {
                if let Some(vs) = self.visual_state.as_mut() {
                    vs.start_char_selection();
                    return InputAction::VisualScroll {
                        offset: vs.scroll_offset,
                    };
                }
                return InputAction::None;
            }
            'V' => {
                if let Some(vs) = self.visual_state.as_mut() {
                    vs.start_line_selection();
                    return InputAction::VisualScroll {
                        offset: vs.scroll_offset,
                    };
                }
                return InputAction::None;
            }
            'y' => {
                // Yank selection. For now, return the fact that yank was requested.
                // The actual text extraction happens at a higher level that has
                // access to the scrollback buffer.
                return InputAction::YankToClipboard(String::new());
            }
            '/' => {
                // Open the search query prompt from within Visual mode. Reuse
                // the same flow Normal-mode search uses: create a fresh
                // `SearchState` in the Prompt phase and switch to Search mode so
                // the query-typing input flow runs. On submit, the
                // `ScrollbackContent` completion path computes the matches and
                // lands back in Visual mode at the bottom-most match (it keys
                // off `search_state` and rebuilds `visual_state`), so resetting
                // the current selection here is enough.
                if let Some(vs) = self.visual_state.as_mut() {
                    vs.reset();
                }
                self.mode = Mode::Search;
                self.search_state = Some(SearchState::new());
                return InputAction::ModeChanged(Mode::Search);
            }
            'n' => {
                // Search lands on the bottom-most match; 'n' moves UP toward
                // older/top results (decrement = ascending-order previous).
                if let Some(vs) = self.visual_state.as_mut() {
                    vs.prev_match();
                    return InputAction::VisualMatchNav;
                }
                return InputAction::None;
            }
            'N' | 'p' => {
                // 'p' (and 'N') move DOWN toward newer/bottom results.
                if let Some(vs) = self.visual_state.as_mut() {
                    vs.next_match();
                    return InputAction::VisualMatchNav;
                }
                return InputAction::None;
            }
            'e' => {
                return InputAction::EditInEditor;
            }
            _ => {}
        }

        InputAction::None
    }

    // -----------------------------------------------------------------------
    // Search mode
    // -----------------------------------------------------------------------

    fn handle_search_key(&mut self, key: KeyEvent) -> InputAction {
        let search = match self.search_state.as_mut() {
            Some(s) => s,
            None => {
                // No search state -- exit to Normal.
                self.mode = Mode::Normal;
                return InputAction::ModeChanged(Mode::Normal);
            }
        };

        match search.phase {
            SearchPhase::Prompt => {
                match key.code {
                    KeyCode::Esc => {
                        // Cancel search: return to Normal and clear all
                        // search/visual state so no highlights linger.
                        self.search_state = None;
                        self.visual_state = None;
                        self.mode = Mode::Normal;
                        InputAction::SearchCancel
                    }
                    KeyCode::Enter => {
                        let query = search.query_buffer.clone();
                        if query.is_empty() {
                            // Empty query -- cancel.
                            self.search_state = None;
                            self.mode = Mode::Normal;
                            InputAction::SearchCancel
                        } else {
                            search.confirmed_query = Some(query.clone());
                            search.phase = SearchPhase::Navigation;
                            InputAction::SearchConfirm(query)
                        }
                    }
                    KeyCode::Backspace => {
                        search.query_buffer.pop();
                        InputAction::SearchPrompt
                    }
                    KeyCode::Char(c) => {
                        search.query_buffer.push(c);
                        InputAction::SearchPrompt
                    }
                    _ => InputAction::None,
                }
            }
            SearchPhase::Navigation => {
                match key.code {
                    KeyCode::Esc => {
                        // Exit search mode: return to Normal and clear all
                        // search/visual state so no highlights linger.
                        self.search_state = None;
                        self.visual_state = None;
                        self.mode = Mode::Normal;
                        InputAction::SearchCancel
                    }
                    KeyCode::Char('n') => {
                        // Navigate upward (earlier in scrollback)
                        search.prev_match();
                        InputAction::SearchNavigate
                    }
                    KeyCode::Char('N') => {
                        // Navigate downward (later in scrollback)
                        search.next_match();
                        InputAction::SearchNavigate
                    }
                    _ => InputAction::None,
                }
            }
        }
    }

    // -----------------------------------------------------------------------
    // Session Manager mode
    // -----------------------------------------------------------------------

    fn handle_session_manager_key(&mut self, key: KeyEvent) -> InputAction {
        use crate::client::session_manager::{SessionManagerAction, SubMode};

        let sm = match self.session_manager.as_mut() {
            Some(s) => s,
            None => {
                self.mode = Mode::Normal;
                return InputAction::ModeChanged(Mode::Normal);
            }
        };

        // Any keystroke at all means the user is driving the overlay, so the
        // selection must stop tracking the current session. One site rather
        // than one per navigation key: a missed site is a cursor that gets
        // yanked back by the next server push, and there is no cost to
        // freezing on a key that turns out not to move anything.
        sm.freeze_selection();

        // The search bar owns every keystroke while it is focused -- before the
        // sub-modes and before the chord engine, so `q`/`j`/`d`/... are plain
        // text and nothing is a command. (The invariant that focus can only be
        // on the search bar in `SubMode::Navigate` makes the ordering safe.)
        if sm.search_focused {
            return match key.code {
                // Esc closes the overlay outright, exactly as it does from the
                // tree -- it does not merely clear the query.
                KeyCode::Esc => {
                    self.session_manager = None;
                    self.mode = Mode::Normal;
                    InputAction::SessionManagerClose
                }
                // Hand focus to the tree without also moving the selection or
                // activating a row on this same keystroke.
                KeyCode::Tab | KeyCode::Down | KeyCode::Enter => {
                    sm.focus_tree();
                    InputAction::SessionManagerUpdate
                }
                KeyCode::Backspace => {
                    sm.pop_query_char();
                    InputAction::SessionManagerUpdate
                }
                KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    sm.clear_query();
                    InputAction::SessionManagerUpdate
                }
                KeyCode::Char(c)
                    if key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT =>
                {
                    sm.push_query_char(c);
                    InputAction::SessionManagerUpdate
                }
                _ => InputAction::None,
            };
        }

        // Handle sub-modes first.
        match &sm.sub_mode {
            SubMode::ConfirmDelete { .. } => {
                return match key.code {
                    KeyCode::Char('y') | KeyCode::Char('Y') => {
                        let action = sm.handle_confirm_delete(true);
                        InputAction::SessionManagerAction(action)
                    }
                    _ => {
                        let _ = sm.handle_confirm_delete(false);
                        InputAction::SessionManagerUpdate
                    }
                };
            }
            SubMode::ConfirmDisconnect { .. } => {
                // `ConfirmDelete`'s shape exactly: `y` confirms, anything else
                // cancels rather than leaving a live confirmation armed.
                return match key.code {
                    KeyCode::Char('y') | KeyCode::Char('Y') => {
                        let action = sm.handle_confirm_disconnect(true);
                        InputAction::SessionManagerAction(action)
                    }
                    _ => {
                        let _ = sm.handle_confirm_disconnect(false);
                        InputAction::SessionManagerUpdate
                    }
                };
            }
            SubMode::CreateFolder(_) => {
                return match key.code {
                    KeyCode::Esc => {
                        sm.sub_mode = SubMode::Navigate;
                        InputAction::SessionManagerUpdate
                    }
                    KeyCode::Enter => {
                        if let SubMode::CreateFolder(name) = &sm.sub_mode {
                            let name = name.clone();
                            let server = sm.sub_mode_server();
                            sm.sub_mode = SubMode::Navigate;
                            if name.is_empty() {
                                InputAction::SessionManagerUpdate
                            } else {
                                InputAction::SessionManagerAction(
                                    SessionManagerAction::CreateFolder { server, name },
                                )
                            }
                        } else {
                            InputAction::None
                        }
                    }
                    KeyCode::Backspace => {
                        if let SubMode::CreateFolder(ref mut buf) = sm.sub_mode {
                            buf.pop();
                        }
                        InputAction::SessionManagerUpdate
                    }
                    KeyCode::Char(c) => {
                        if let SubMode::CreateFolder(ref mut buf) = sm.sub_mode {
                            buf.push(c);
                        }
                        InputAction::SessionManagerUpdate
                    }
                    _ => InputAction::None,
                };
            }
            SubMode::CreateSession { .. } => {
                return self.handle_session_manager_create_session_key(key);
            }
            SubMode::MoveSession { .. } => {
                return self.handle_session_manager_move_key(key);
            }
            SubMode::Rename { .. } => {
                // Text input for a rename, mirroring CreateFolder's editing.
                return match key.code {
                    KeyCode::Esc => {
                        sm.sub_mode = SubMode::Navigate;
                        InputAction::SessionManagerUpdate
                    }
                    KeyCode::Enter => {
                        let action = sm.confirm_rename();
                        match action {
                            SessionManagerAction::None => InputAction::SessionManagerUpdate,
                            _ => InputAction::SessionManagerAction(action),
                        }
                    }
                    KeyCode::Backspace => {
                        if let SubMode::Rename { ref mut buffer, .. } = sm.sub_mode {
                            buffer.pop();
                        }
                        InputAction::SessionManagerUpdate
                    }
                    KeyCode::Char(c) => {
                        if let SubMode::Rename { ref mut buffer, .. } = sm.sub_mode {
                            buffer.push(c);
                        }
                        InputAction::SessionManagerUpdate
                    }
                    _ => InputAction::None,
                };
            }
            SubMode::Navigate => {} // Fall through to chord/navigation keys.
        }

        // `/` moves focus to the search bar. Intercepted ahead of the chord
        // engine so a user-configured `/` chord cannot swallow it.
        if key.code == KeyCode::Char('/') && key.modifiers.is_empty() {
            sm.focus_search();
            return InputAction::SessionManagerUpdate;
        }

        // Chord engine (Navigate mode): configured chords are checked before
        // the legacy hardcoded keys. Only plain chars (no Ctrl/Alt) participate.
        let is_plain_char = matches!(key.code, KeyCode::Char(_))
            && (key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT);

        if sm.pending_chord().is_some() {
            // Mid-chord: a plain char may complete it; anything else cancels.
            if let KeyCode::Char(c) = key.code {
                if is_plain_char {
                    use crate::client::session_manager::ChordOutcome;
                    return match sm.feed_chord(c) {
                        ChordOutcome::Binding(b) => {
                            let action = sm.apply_binding(b);
                            match action {
                                SessionManagerAction::None => InputAction::SessionManagerUpdate,
                                _ => InputAction::SessionManagerAction(action),
                            }
                        }
                        // Unmatched second key -> pending cleared, consume.
                        _ => InputAction::SessionManagerUpdate,
                    };
                }
            }
            // Non-char key while pending: cancel the chord and consume the key.
            sm.clear_pending_chord();
            return InputAction::SessionManagerUpdate;
        }

        if let KeyCode::Char(c) = key.code {
            if is_plain_char {
                use crate::client::session_manager::ChordOutcome;
                match sm.feed_chord(c) {
                    ChordOutcome::Pending => return InputAction::SessionManagerUpdate,
                    ChordOutcome::Binding(b) => {
                        let action = sm.apply_binding(b);
                        return match action {
                            SessionManagerAction::None => InputAction::SessionManagerUpdate,
                            _ => InputAction::SessionManagerAction(action),
                        };
                    }
                    ChordOutcome::Cleared => return InputAction::SessionManagerUpdate,
                    // Fall through to the legacy hardcoded keys below.
                    ChordOutcome::NoMatch => {}
                }
            }
        }

        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => {
                self.session_manager = None;
                self.mode = Mode::Normal;
                InputAction::SessionManagerClose
            }
            // Space toggles a pane mark for the "add to view" multi-select.
            // Whitespace can't be a chord (rejected by `is_valid_chord`), so the
            // chord engine returns `NoMatch` and we land here.
            KeyCode::Char(' ') => {
                sm.toggle_mark();
                InputAction::SessionManagerUpdate
            }
            KeyCode::Char('j') | KeyCode::Down => {
                sm.select_next();
                InputAction::SessionManagerUpdate
            }
            KeyCode::Char('k') | KeyCode::Up => {
                sm.select_prev();
                InputAction::SessionManagerUpdate
            }
            KeyCode::Enter => {
                let action = sm.handle_enter();
                match action {
                    SessionManagerAction::None => InputAction::SessionManagerUpdate,
                    _ => InputAction::SessionManagerAction(action),
                }
            }
            KeyCode::Char('l') | KeyCode::Right => {
                let action = sm.handle_expand();
                match action {
                    SessionManagerAction::None => InputAction::SessionManagerUpdate,
                    _ => InputAction::SessionManagerAction(action),
                }
            }
            KeyCode::Char('h') | KeyCode::Left => {
                sm.collapse_selected();
                InputAction::SessionManagerUpdate
            }
            KeyCode::Char('+') => {
                sm.expand_selected();
                InputAction::SessionManagerUpdate
            }
            KeyCode::Char('-') => {
                sm.collapse_selected();
                InputAction::SessionManagerUpdate
            }
            KeyCode::Char('d') => {
                let action = sm.handle_delete_key();
                match action {
                    SessionManagerAction::None => InputAction::SessionManagerUpdate,
                    _ => InputAction::SessionManagerAction(action),
                }
            }
            KeyCode::Char('c') => {
                sm.handle_create_folder_key();
                InputAction::SessionManagerUpdate
            }
            KeyCode::Char('n') => {
                sm.handle_create_session_key();
                InputAction::SessionManagerUpdate
            }
            KeyCode::Char('m') => {
                sm.handle_move_key();
                InputAction::SessionManagerUpdate
            }
            _ => InputAction::None,
        }
    }

    fn handle_session_manager_create_session_key(&mut self, key: KeyEvent) -> InputAction {
        use crate::client::session_manager::{CreatePhase, SessionManagerAction, SubMode};

        let sm = match self.session_manager.as_mut() {
            Some(s) => s,
            None => return InputAction::None,
        };

        // Determine current phase and collect data before mutation.
        let is_enter_name = matches!(
            sm.sub_mode,
            SubMode::CreateSession {
                phase: CreatePhase::EnterName,
                ..
            }
        );
        let is_select_folder = matches!(
            sm.sub_mode,
            SubMode::CreateSession {
                phase: CreatePhase::SelectFolder { .. },
                ..
            }
        );

        if is_enter_name {
            match key.code {
                KeyCode::Esc => {
                    sm.sub_mode = SubMode::Navigate;
                    InputAction::SessionManagerUpdate
                }
                KeyCode::Enter => {
                    // Extract name and folder list before mutation.
                    let current_name = if let SubMode::CreateSession { ref name, .. } = sm.sub_mode
                    {
                        name.clone()
                    } else {
                        String::new()
                    };
                    if current_name.is_empty() {
                        sm.sub_mode = SubMode::Navigate;
                        InputAction::SessionManagerUpdate
                    } else {
                        let mut folders = sm.folder_names();
                        folders.sort();
                        folders.insert(0, "(none)".to_string());
                        sm.sub_mode = SubMode::CreateSession {
                            name: current_name,
                            phase: CreatePhase::SelectFolder {
                                folders,
                                selected: 0,
                            },
                        };
                        InputAction::SessionManagerUpdate
                    }
                }
                KeyCode::Backspace => {
                    if let SubMode::CreateSession { ref mut name, .. } = sm.sub_mode {
                        name.pop();
                    }
                    InputAction::SessionManagerUpdate
                }
                KeyCode::Char(c) => {
                    if let SubMode::CreateSession { ref mut name, .. } = sm.sub_mode {
                        name.push(c);
                    }
                    InputAction::SessionManagerUpdate
                }
                _ => InputAction::None,
            }
        } else if is_select_folder {
            match key.code {
                KeyCode::Esc => {
                    sm.sub_mode = SubMode::Navigate;
                    InputAction::SessionManagerUpdate
                }
                KeyCode::Char('j') | KeyCode::Down => {
                    if let SubMode::CreateSession {
                        phase:
                            CreatePhase::SelectFolder {
                                ref folders,
                                ref mut selected,
                            },
                        ..
                    } = sm.sub_mode
                    {
                        if !folders.is_empty() {
                            *selected = (*selected + 1) % folders.len();
                        }
                    }
                    InputAction::SessionManagerUpdate
                }
                KeyCode::Char('k') | KeyCode::Up => {
                    if let SubMode::CreateSession {
                        phase:
                            CreatePhase::SelectFolder {
                                ref folders,
                                ref mut selected,
                            },
                        ..
                    } = sm.sub_mode
                    {
                        if !folders.is_empty() {
                            if *selected == 0 {
                                *selected = folders.len() - 1;
                            } else {
                                *selected -= 1;
                            }
                        }
                    }
                    InputAction::SessionManagerUpdate
                }
                KeyCode::Enter => {
                    let (session_name, folder) = if let SubMode::CreateSession {
                        ref name,
                        phase:
                            CreatePhase::SelectFolder {
                                ref folders,
                                selected,
                            },
                    } = sm.sub_mode
                    {
                        let folder_name = folders.get(selected).cloned();
                        let folder = folder_name.filter(|f| f != "(none)");
                        (name.clone(), folder)
                    } else {
                        (String::new(), None)
                    };
                    let server = sm.sub_mode_server();
                    sm.sub_mode = SubMode::Navigate;
                    InputAction::SessionManagerAction(SessionManagerAction::CreateSession {
                        server,
                        name: session_name,
                        folder,
                    })
                }
                _ => InputAction::None,
            }
        } else {
            InputAction::None
        }
    }

    fn handle_session_manager_move_key(&mut self, key: KeyEvent) -> InputAction {
        use crate::client::session_manager::{SessionManagerAction, SubMode};

        let sm = match self.session_manager.as_mut() {
            Some(s) => s,
            None => return InputAction::None,
        };

        if let SubMode::MoveSession {
            ref session,
            ref folders,
            ref mut selected,
        } = sm.sub_mode
        {
            match key.code {
                KeyCode::Esc => {
                    sm.sub_mode = SubMode::Navigate;
                    InputAction::SessionManagerUpdate
                }
                KeyCode::Char('j') | KeyCode::Down => {
                    if !folders.is_empty() {
                        *selected = (*selected + 1) % folders.len();
                    }
                    InputAction::SessionManagerUpdate
                }
                KeyCode::Char('k') | KeyCode::Up => {
                    if !folders.is_empty() {
                        if *selected == 0 {
                            *selected = folders.len() - 1;
                        } else {
                            *selected -= 1;
                        }
                    }
                    InputAction::SessionManagerUpdate
                }
                KeyCode::Enter => {
                    let folder_name = folders.get(*selected).cloned();
                    let folder = folder_name.filter(|f| f != "(none)");
                    let session_name = session.clone();
                    sm.sub_mode = SubMode::Navigate;
                    let server = sm.sub_mode_server();
                    InputAction::SessionManagerAction(SessionManagerAction::MoveSession {
                        server,
                        session: session_name,
                        folder,
                    })
                }
                _ => InputAction::None,
            }
        } else {
            InputAction::None
        }
    }

    // -----------------------------------------------------------------------
    // Folder select overlay
    // -----------------------------------------------------------------------

    fn handle_folder_select_key(&mut self, key: KeyEvent) -> InputAction {
        let overlay = match self.folder_select.as_mut() {
            Some(o) => o,
            None => return InputAction::None,
        };

        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => {
                self.folder_select = None;
                self.mode = Mode::Normal;
                InputAction::FolderSelectClose
            }
            KeyCode::Char('j') | KeyCode::Down => {
                if !overlay.folders.is_empty() {
                    overlay.selected = (overlay.selected + 1) % overlay.folders.len();
                }
                InputAction::FolderSelectUpdate
            }
            KeyCode::Char('k') | KeyCode::Up => {
                if !overlay.folders.is_empty() {
                    if overlay.selected == 0 {
                        overlay.selected = overlay.folders.len() - 1;
                    } else {
                        overlay.selected -= 1;
                    }
                }
                InputAction::FolderSelectUpdate
            }
            KeyCode::Enter => {
                let selected_name = overlay.folders.get(overlay.selected).cloned();
                let session = overlay.session_name.clone();
                self.folder_select = None;
                self.mode = Mode::Normal;
                // "(none)" means move to top-level (no folder)
                let folder = selected_name.filter(|n| n != "(none)");
                InputAction::FolderSelectConfirm { session, folder }
            }
            _ => InputAction::None,
        }
    }

    /// Update the folder selection overlay with available folders,
    /// filtering out the current session's folder.
    pub fn update_folder_list(
        &mut self,
        all_folders: Vec<String>,
        current_folder: Option<String>,
        session_name: String,
    ) {
        let mut folders: Vec<String> = vec!["(none)".to_string()];
        for f in all_folders {
            if current_folder.as_deref() != Some(&f) {
                folders.push(f);
            }
        }
        // If session is already at top-level, remove "(none)"
        if current_folder.is_none() {
            folders.retain(|f| f != "(none)");
        }
        // Keep the highlight on the folder the user had chosen, by NAME.
        //
        // This runs on every `SessionTree` the client receives, and since the
        // sidebar's session-tree panel subscribes to the server's push, that is
        // now every structural change anywhere -- not just the reply this
        // overlay asked for. Rebuilding at index 0 would yank the selection back
        // to the top whenever somebody else created a session.
        let selected = self
            .folder_select
            .as_ref()
            .and_then(|prev| prev.folders.get(prev.selected))
            .and_then(|name| folders.iter().position(|f| f == name))
            .unwrap_or(0);
        self.folder_select = Some(FolderSelectOverlay {
            folders,
            selected,
            session_name,
        });
    }

    // -----------------------------------------------------------------------
    // Session switch overlay
    // -----------------------------------------------------------------------

    fn handle_session_switch_key(&mut self, key: KeyEvent) -> InputAction {
        let overlay = match self.session_switch.as_mut() {
            Some(o) => o,
            None => return InputAction::None,
        };

        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => {
                self.session_switch = None;
                self.mode = Mode::Normal;
                InputAction::SessionSwitchClose
            }
            KeyCode::Char('j') | KeyCode::Down => {
                // Navigation wraps over the WHOLE combined list (views first,
                // then sessions), so with views-only (no entries yet) j/k still
                // works — hence the guard is `total`, not `entries.is_empty()`.
                let total = overlay.views.len() + overlay.entries.len();
                if total != 0 {
                    overlay.selected = (overlay.selected + 1) % total;
                }
                // The user is now driving the highlight; freeze it against
                // re-snapping when later async trees merge in.
                overlay.selection_initialized = true;
                InputAction::SessionSwitchUpdate
            }
            KeyCode::Char('k') | KeyCode::Up => {
                let total = overlay.views.len() + overlay.entries.len();
                if total != 0 {
                    if overlay.selected == 0 {
                        overlay.selected = total - 1;
                    } else {
                        overlay.selected -= 1;
                    }
                }
                // The user is now driving the highlight; freeze it against
                // re-snapping when later async trees merge in.
                overlay.selection_initialized = true;
                InputAction::SessionSwitchUpdate
            }
            KeyCode::Enter | KeyCode::Char('l') => {
                // Views occupy `0..views.len()`; sessions follow. Resolve the
                // combined index to the region it lands in.
                let view_count = overlay.views.len();
                let total = view_count + overlay.entries.len();
                let selected = overlay.selected;
                if total == 0 {
                    self.session_switch = None;
                    self.mode = Mode::Normal;
                    InputAction::SessionSwitchClose
                } else if selected < view_count {
                    self.session_switch = None;
                    self.mode = Mode::Normal;
                    InputAction::ViewActivate { index: selected }
                } else {
                    let entry = overlay.entries.get(selected - view_count).cloned();
                    self.session_switch = None;
                    self.mode = Mode::Normal;
                    if let Some(entry) = entry {
                        InputAction::SessionSwitchConfirm {
                            server: entry.server,
                            session: entry.name,
                        }
                    } else {
                        InputAction::SessionSwitchClose
                    }
                }
            }
            _ => InputAction::None,
        }
    }

    /// Handle a keystroke while the agent switcher is open.
    ///
    /// No type-to-filter: a key the list has no use for does nothing, exactly
    /// as in the session switcher, and is never forwarded to the pane.
    fn handle_agent_switch_key(&mut self, key: KeyEvent) -> InputAction {
        let overlay = match self.agent_switch.as_mut() {
            Some(o) => o,
            None => return InputAction::None,
        };
        let close = |this: &mut Self, action: InputAction| {
            this.agent_switch = None;
            this.mode = Mode::Normal;
            action
        };
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => close(self, InputAction::AgentSwitchClose),
            KeyCode::Char('l') => match overlay.selected_target() {
                Some(target) => close(self, InputAction::AgentSwitchConfirm(target)),
                None => close(self, InputAction::AgentSwitchClose),
            },
            _ => match crate::client::sidebar::nav::nav_key(&key) {
                Some(crate::client::sidebar::nav::NavKey::Activate) => {
                    match overlay.selected_target() {
                        Some(target) => close(self, InputAction::AgentSwitchConfirm(target)),
                        None => close(self, InputAction::AgentSwitchClose),
                    }
                }
                Some(cmd) => {
                    overlay.navigate(cmd);
                    InputAction::AgentSwitchUpdate
                }
                None => InputAction::None,
            },
        }
    }

    /// Handle a keystroke while the tab picker is open. A key the list has no
    /// use for does nothing and never reaches the pane.
    fn handle_tab_picker_key(&mut self, key: KeyEvent) -> InputAction {
        let overlay = match self.tab_picker.as_mut() {
            Some(o) => o,
            None => return InputAction::None,
        };
        let close = |this: &mut Self, action: InputAction| {
            this.tab_picker = None;
            this.mode = Mode::Normal;
            action
        };
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => close(self, InputAction::TabPickerClose),
            _ => match crate::client::sidebar::nav::nav_key(&key) {
                Some(crate::client::sidebar::nav::NavKey::Activate) => {
                    match (overlay.target(), overlay.current_session()) {
                        (Some((session, tab_id)), Some(current)) => {
                            let conn = overlay.conn().clone();
                            let current = current.to_owned();
                            let pane = overlay.pane;
                            close(
                                self,
                                InputAction::TabPickerConfirm {
                                    conn,
                                    session,
                                    tab_id,
                                    current,
                                    pane,
                                },
                            )
                        }
                        _ => InputAction::None,
                    }
                }
                Some(cmd) => {
                    overlay.navigate(cmd);
                    InputAction::TabPickerUpdate
                }
                None => InputAction::None,
            },
        }
    }

    /// Handle a keystroke while the layout switcher is open. A key the list has
    /// no use for does nothing and never reaches the pane.
    fn handle_layout_switch_key(&mut self, key: KeyEvent) -> InputAction {
        let overlay = match self.layout_switch.as_mut() {
            Some(o) => o,
            None => return InputAction::None,
        };
        let close = |this: &mut Self, action: InputAction| {
            this.layout_switch = None;
            this.mode = Mode::Normal;
            action
        };
        let confirm = |this: &mut Self, choice: Option<InputAction>| {
            close(this, choice.unwrap_or(InputAction::LayoutSwitchClose))
        };
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => close(self, InputAction::LayoutSwitchClose),
            KeyCode::Char('l') => {
                let choice = overlay.choice();
                confirm(self, choice)
            }
            _ => match crate::client::sidebar::nav::nav_key(&key) {
                Some(crate::client::sidebar::nav::NavKey::Activate) => {
                    let choice = overlay.choice();
                    confirm(self, choice)
                }
                Some(cmd) => {
                    overlay.navigate(cmd);
                    InputAction::LayoutSwitchUpdate
                }
                None => InputAction::None,
            },
        }
    }

    /// Handle a keystroke while the view-picker overlay is open.
    fn handle_view_picker_key(&mut self, key: KeyEvent) -> InputAction {
        let overlay = match self.view_picker.as_mut() {
            Some(o) => o,
            None => return InputAction::None,
        };
        let rows = overlay.row_count();
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => {
                self.view_picker = None;
                self.mode = Mode::Normal;
                InputAction::ViewPickerClose
            }
            KeyCode::Char('j') | KeyCode::Down => {
                overlay.selected = (overlay.selected + 1) % rows;
                InputAction::ViewPickerUpdate
            }
            KeyCode::Char('k') | KeyCode::Up => {
                overlay.selected = if overlay.selected == 0 {
                    rows - 1
                } else {
                    overlay.selected - 1
                };
                InputAction::ViewPickerUpdate
            }
            KeyCode::Enter | KeyCode::Char('l') => {
                let target = overlay.target();
                self.view_picker = None;
                self.mode = Mode::Normal;
                InputAction::ViewPickerConfirm { view: target }
            }
            _ => InputAction::None,
        }
    }

    /// Merge one server's sessions (tagged with its [`ConnId`]) into the session
    /// switch overlay, replacing any prior rows for that server.
    pub fn merge_session_switch(
        &mut self,
        server: ConnId,
        sessions: Vec<(String, bool, Option<String>)>,
    ) {
        if let Some(ref mut ss) = self.session_switch {
            ss.merge_server(server, sessions);
        }
    }

    // -----------------------------------------------------------------------
    // Rename overlay
    // -----------------------------------------------------------------------

    fn handle_rename_overlay_key(&mut self, key: KeyEvent) -> InputAction {
        let overlay = match self.rename_overlay.as_mut() {
            Some(o) => o,
            None => return InputAction::None,
        };

        match key.code {
            KeyCode::Esc => {
                // Cancel rename, close overlay.
                self.rename_overlay = None;
                self.rename_explicit = None;
                // Return to Normal after cancelling.
                self.mode = Mode::Normal;
                InputAction::ModeChanged(Mode::Normal)
            }
            KeyCode::Enter => {
                // Confirm rename: send the appropriate command.
                let name = overlay.buffer.clone();
                let target = overlay.target.clone();
                self.rename_overlay = None;
                self.mode = Mode::Normal;
                if let Some(explicit) = self.rename_explicit.take() {
                    return match explicit.command(name) {
                        (None, command) => InputAction::Execute(command),
                        (Some(conn), command) => InputAction::ExecuteOn { conn, command },
                    };
                }
                match target {
                    RenameTarget::NewSession => InputAction::NewSession(name),
                    RenameTarget::NewView => InputAction::NewView(name),
                    RenameTarget::ViewRename => InputAction::ViewRename(name),
                    RenameTarget::Folder => InputAction::None,
                    _ => {
                        let cmd = match target {
                            RenameTarget::Pane => RemuxCommand::PaneRename(name),
                            RenameTarget::Tab => RemuxCommand::TabRename(name),
                            RenameTarget::Session => RemuxCommand::SessionRename(name),
                            RenameTarget::Folder
                            | RenameTarget::NewSession
                            | RenameTarget::NewView
                            | RenameTarget::ViewRename => unreachable!(),
                        };
                        InputAction::Execute(cmd)
                    }
                }
            }
            KeyCode::Backspace => {
                overlay.buffer.pop();
                if overlay.cursor > 0 {
                    overlay.cursor -= 1;
                }
                InputAction::RenameUpdate(overlay.buffer.clone())
            }
            KeyCode::Char(c) => {
                overlay.buffer.push(c);
                overlay.cursor += 1;
                InputAction::RenameUpdate(overlay.buffer.clone())
            }
            _ => InputAction::None,
        }
    }

    // -----------------------------------------------------------------------
    // Command palette
    // -----------------------------------------------------------------------

    fn handle_command_palette_key(&mut self, key: KeyEvent) -> InputAction {
        let palette = match self.command_palette.as_mut() {
            Some(p) => p,
            None => return InputAction::None,
        };

        match key.code {
            KeyCode::Esc => {
                self.command_palette = None;
                // The palette is opened from Command mode via `:`, but Esc
                // should return to Normal (not the which-key COMMAND popup).
                // Clear any pending which-key chord so the next keystroke is
                // handled as a normal key rather than a group binding.
                self.mode = Mode::Normal;
                self.keybinding_state.reset();
                InputAction::CommandPaletteClose
            }
            KeyCode::Enter => {
                let input = palette.current_input();
                self.command_palette = None;
                // Close the palette and leave the chord state clean, then run
                // the picked action through the SAME path a keybinding takes.
                // That is what makes the client-only actions (ViewNew,
                // SessionQuickSwitch, ...) work from the palette, and keeps
                // the overlay-opening commands behaving identically either
                // way. `execute_action_chain` overrides the mode itself when
                // the action calls for it.
                self.mode = Mode::Normal;
                self.keybinding_state.reset();
                if resolve_action(&input).is_none() {
                    return InputAction::CommandPaletteClose;
                }
                self.execute_action_chain(&[input])
            }
            KeyCode::Tab => {
                palette.tab_complete(false);
                InputAction::CommandPaletteComplete
            }
            KeyCode::BackTab => {
                palette.tab_complete(true);
                InputAction::CommandPaletteComplete
            }
            KeyCode::Backspace => {
                palette.backspace();
                InputAction::CommandPaletteUpdate
            }
            KeyCode::Up => {
                palette.select_prev();
                InputAction::CommandPaletteUpdate
            }
            KeyCode::Down => {
                palette.select_next();
                InputAction::CommandPaletteUpdate
            }
            KeyCode::Char(c) => {
                palette.insert_char(c);
                InputAction::CommandPaletteUpdate
            }
            _ => InputAction::None,
        }
    }
}

// ---------------------------------------------------------------------------
// Key event -> byte conversion (for Insert mode PTY forwarding)
// ---------------------------------------------------------------------------

/// Convert a crossterm `KeyEvent` to the byte sequence that should be sent to
/// a PTY. Returns `None` for key events that have no PTY representation.
pub(crate) fn key_event_to_bytes(key: &KeyEvent, application_cursor_keys: bool) -> Option<Vec<u8>> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    // xterm's modifier parameter -- the encoding readline, vim, tmux and every
    // other terminal app already reads for modified cursor/nav/function keys.
    // 1 means "unmodified", and the sequences below then drop the `1;<n>` part
    // entirely: an app that only knows the bare forms must keep seeing exactly
    // the bare forms. Note this folds ALT into the parameter for those keys
    // instead of prefixing an ESC, matching xterm/tmux; the ESC-prefix
    // convention below is still right for Char/Enter/Tab/Backspace.
    let mod_param = 1
        + u8::from(key.modifiers.contains(KeyModifiers::SHIFT))
        + 2 * u8::from(alt)
        + 4 * u8::from(ctrl);

    match key.code {
        KeyCode::Char(c) if ctrl => {
            // Ctrl+A..Z -> 0x01..0x1A
            let byte = c.to_ascii_lowercase();
            if byte.is_ascii_lowercase() {
                let ctrl_byte = byte as u8 - b'a' + 1;
                Some(wrap_alt(alt, ctrl_byte))
            } else {
                Option::None
            }
        }
        KeyCode::Char(c) => {
            let mut buf = [0u8; 4];
            let s = c.encode_utf8(&mut buf);
            if alt {
                let mut bytes = vec![0x1b];
                bytes.extend_from_slice(s.as_bytes());
                Some(bytes)
            } else {
                Some(s.as_bytes().to_vec())
            }
        }
        KeyCode::Enter => Some(wrap_alt(alt, b'\r')),
        // Shift+Tab is CSI Z. Terminals report it either as its own key code or,
        // under the CSI-u/kitty protocol, as Tab carrying SHIFT -- so both have
        // to be matched ahead of the plain-Tab arm, which would otherwise
        // flatten the shift away into a bare HT.
        KeyCode::BackTab => Some(escape_seq(alt, b"[Z")),
        KeyCode::Tab if key.modifiers.contains(KeyModifiers::SHIFT) => Some(escape_seq(alt, b"[Z")),
        KeyCode::Tab => Some(wrap_alt(alt, b'\t')),
        KeyCode::Backspace => Some(wrap_alt(alt, 0x7f)),
        KeyCode::Esc => Some(vec![0x1b]),
        KeyCode::Up => Some(csi_final_key(mod_param, b'A', application_cursor_keys)),
        KeyCode::Down => Some(csi_final_key(mod_param, b'B', application_cursor_keys)),
        KeyCode::Right => Some(csi_final_key(mod_param, b'C', application_cursor_keys)),
        KeyCode::Left => Some(csi_final_key(mod_param, b'D', application_cursor_keys)),
        KeyCode::Home => Some(csi_final_key(mod_param, b'H', application_cursor_keys)),
        KeyCode::End => Some(csi_final_key(mod_param, b'F', application_cursor_keys)),
        KeyCode::Insert => Some(tilde_key(mod_param, 2)),
        KeyCode::Delete => Some(tilde_key(mod_param, 3)),
        KeyCode::PageUp => Some(tilde_key(mod_param, 5)),
        KeyCode::PageDown => Some(tilde_key(mod_param, 6)),
        // F1-F4 are SS3 keys and F5+ are tilde keys. That split is an xterm
        // quirk rather than a pattern, but terminfo and every app that reads it
        // expect exactly this, so the two halves encode differently.
        KeyCode::F(n) => match n {
            1 => Some(csi_final_key(mod_param, b'P', true)),
            2 => Some(csi_final_key(mod_param, b'Q', true)),
            3 => Some(csi_final_key(mod_param, b'R', true)),
            4 => Some(csi_final_key(mod_param, b'S', true)),
            5 => Some(tilde_key(mod_param, 15)),
            6 => Some(tilde_key(mod_param, 17)),
            7 => Some(tilde_key(mod_param, 18)),
            8 => Some(tilde_key(mod_param, 19)),
            9 => Some(tilde_key(mod_param, 20)),
            10 => Some(tilde_key(mod_param, 21)),
            11 => Some(tilde_key(mod_param, 23)),
            12 => Some(tilde_key(mod_param, 24)),
            _ => Option::None,
        },
        _ => Option::None,
    }
}

/// Encode a key whose bare form is `ESC [ <final>` -- or the SS3 form
/// `ESC O <final>` when `ss3` is set -- carrying xterm's modifier parameter.
///
/// A modified key always takes the CSI form: xterm never emits SS3 for one, so
/// an app that has turned on application cursor keys still expects
/// `ESC [ 1 ; 5 C` for Ctrl+Right, not an SS3 variant it has no entry for.
fn csi_final_key(mod_param: u8, final_byte: u8, ss3: bool) -> Vec<u8> {
    if mod_param > 1 {
        let mut seq = format!("\x1b[1;{mod_param}").into_bytes();
        seq.push(final_byte);
        seq
    } else if ss3 {
        vec![0x1b, b'O', final_byte]
    } else {
        vec![0x1b, b'[', final_byte]
    }
}

/// Encode a "tilde" key (`ESC [ <n> ~`) carrying xterm's modifier parameter.
fn tilde_key(mod_param: u8, n: u8) -> Vec<u8> {
    if mod_param > 1 {
        format!("\x1b[{n};{mod_param}~").into_bytes()
    } else {
        format!("\x1b[{n}~").into_bytes()
    }
}

/// Wrap a single byte with an optional Alt prefix (ESC).
fn wrap_alt(alt: bool, byte: u8) -> Vec<u8> {
    if alt {
        vec![0x1b, byte]
    } else {
        vec![byte]
    }
}

/// Build an escape sequence, optionally prefixed with ESC for Alt.
fn escape_seq(alt: bool, suffix: &[u8]) -> Vec<u8> {
    let mut seq = Vec::with_capacity(if alt { 1 } else { 0 } + 1 + suffix.len());
    if alt {
        seq.push(0x1b);
    }
    seq.push(0x1b);
    seq.extend_from_slice(suffix);
    seq
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::keybindings::tree_path;
    use crossterm::event::KeyEventKind;

    fn make_key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent {
            code,
            modifiers,
            kind: KeyEventKind::Press,
            state: crossterm::event::KeyEventState::NONE,
        }
    }

    fn char_key(c: char) -> KeyEvent {
        make_key(KeyCode::Char(c), KeyModifiers::NONE)
    }

    fn esc_key() -> KeyEvent {
        make_key(KeyCode::Esc, KeyModifiers::NONE)
    }

    fn enter_key() -> KeyEvent {
        make_key(KeyCode::Enter, KeyModifiers::NONE)
    }

    fn ctrl_key(c: char) -> KeyEvent {
        make_key(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    #[test]
    fn prefix_m_asks_for_a_mirror_toggle_and_leaves_the_flag_alone() {
        let mut handler = InputHandler::with_defaults();
        handler.handle_key(ctrl_key('a'));
        assert_eq!(handler.handle_key(char_key('m')), InputAction::MirrorToggle);
        assert_eq!(handler.mode, Mode::Normal);
        assert!(!handler.mirror);
    }

    #[test]
    fn mirror_reaches_panes_only_in_normal_mode_with_no_overlay() {
        let mut handler = InputHandler::with_defaults();
        assert!(!handler.mirror_reaches_panes(), "not armed");
        handler.mirror = true;
        assert!(handler.mirror_reaches_panes());
        handler.mode = Mode::Visual;
        assert!(!handler.mirror_reaches_panes(), "Visual");
        handler.mode = Mode::Normal;
        handler.handle_key(ctrl_key('a'));
        handler.handle_key(char_key('p'));
        handler.handle_key(char_key('r'));
        assert!(
            handler.rename_overlay.is_some(),
            "fixture: the rename prompt opened"
        );
        assert!(!handler.mirror_reaches_panes(), "a rename prompt");
    }

    #[test]
    fn a_cancelled_chord_does_not_exit_mirror() {
        let mut handler = InputHandler::with_defaults();
        handler.mirror = true;
        handler.handle_key(ctrl_key('a'));
        assert_ne!(handler.handle_key(esc_key()), InputAction::MirrorExit);
        assert_eq!(handler.mode, Mode::Normal);
        assert!(handler.mirror);
    }

    #[test]
    fn esc_in_mirror_exits_and_sends_nothing() {
        let mut handler = InputHandler::with_defaults();
        handler.mirror = true;
        assert_eq!(handler.handle_key(esc_key()), InputAction::MirrorExit);
    }

    #[test]
    fn esc_without_mirror_is_sent() {
        let mut handler = InputHandler::with_defaults();
        assert_eq!(
            handler.handle_key(esc_key()),
            InputAction::SendToPty(vec![0x1b])
        );
    }

    #[test]
    fn alt_key_in_mirror_is_bytes_not_exit() {
        let mut handler = InputHandler::with_defaults();
        handler.mirror = true;
        assert_eq!(
            handler.handle_key(make_key(KeyCode::Char('x'), KeyModifiers::ALT)),
            InputAction::SendToPty(b"\x1bx".to_vec())
        );
        assert!(handler.mirror);
    }

    #[test]
    fn shortcut_and_leader_in_mirror_are_commands() {
        let mut handler = InputHandler::with_defaults();
        handler.mirror = true;
        assert_eq!(
            handler.handle_key(make_key(KeyCode::Char('l'), KeyModifiers::ALT)),
            InputAction::Execute(RemuxCommand::PaneFocusRight)
        );
        assert!(matches!(
            handler.handle_key(ctrl_key('a')),
            InputAction::ShowWhichKey { .. }
        ));
        assert_eq!(handler.mode, Mode::Command);
        assert!(handler.mirror);
    }

    #[test]
    fn chord_returns_to_an_armed_normal() {
        let mut handler = InputHandler::with_defaults();
        handler.mirror = true;
        handler.handle_key(ctrl_key('a'));
        handler.handle_key(char_key('p'));
        handler.handle_key(char_key('l'));
        assert_eq!(handler.mode, Mode::Normal);
        assert!(handler.mirror);
    }

    #[test]
    fn a_keybinding_rename_forgets_a_menu_target_left_over() {
        let mut handler = InputHandler::with_defaults();
        handler.rename_explicit = Some(crate::client::context_menu::RenameFor::Pane(3));
        handler.handle_key(ctrl_key('a'));
        handler.handle_key(make_key(KeyCode::Char('p'), KeyModifiers::NONE));
        handler.handle_key(make_key(KeyCode::Char('r'), KeyModifiers::NONE));
        assert!(handler.rename_overlay.is_some(), "the prompt opened");
        assert_eq!(handler.rename_explicit, None);
    }

    #[test]
    fn a_binding_hint_prefers_a_shortcut_then_spells_out_the_leader_path() {
        let handler = InputHandler::with_defaults();
        assert_eq!(
            handler.binding_hint("PaneToggleZoom").as_deref(),
            Some("Alt-z")
        );
        assert_eq!(
            handler.binding_hint("PaneClose").as_deref(),
            Some("Ctrl-a p x")
        );
        assert_eq!(handler.binding_hint("PaneToggleZoomFloat"), None);
    }

    /// Build a handler with `Alt-p` registered as a group-prefix shortcut.
    ///
    /// `Alt-p` is no longer a default shortcut, so tests that exercise the
    /// `GroupPrefix` (which-key entry) mechanism register it explicitly here.
    fn handler_with_alt_p_group() -> InputHandler {
        let mut handler = InputHandler::with_defaults();
        let value: toml::Value = "\"Alt-p\" = \"@p\"".parse().unwrap();
        let shortcuts = ShortcutBindings::from_toml(&value).unwrap();
        handler.reload_keybindings(
            KeybindingTree::default(),
            ctrl_key('a'),
            shortcuts,
            SessionManagerBindings::default(),
        );
        handler
    }

    // -- Mode transitions ---------------------------------------------------

    #[test]
    fn normal_to_command_on_leader() {
        let mut handler = InputHandler::with_defaults();
        assert_eq!(handler.mode, Mode::Normal);

        // Default leader is Ctrl-a. Now shows which-key popup at root.
        let action = handler.handle_key(ctrl_key('a'));
        assert_eq!(handler.mode, Mode::Command);
        assert!(matches!(action, InputAction::ShowWhichKey { .. }));
    }

    #[test]
    fn command_to_normal_on_esc() {
        let mut handler = InputHandler::with_defaults();
        handler.mode = Mode::Command;

        let action = handler.handle_key(esc_key());
        assert_eq!(handler.mode, Mode::Normal);
        assert_eq!(action, InputAction::ModeChanged(Mode::Normal));
    }

    #[test]
    fn alt_o_shortcut_returns_session_switch_last() {
        // The default Alt-o shortcut is intercepted client-side and never
        // forwarded to the server as a command.
        let mut handler = InputHandler::with_defaults();
        assert_eq!(handler.mode, Mode::Normal);

        let action = handler.handle_key(make_key(KeyCode::Char('o'), KeyModifiers::ALT));
        assert_eq!(action, InputAction::SessionSwitchLast);
        // Stays in Normal mode -- no overlay/mode transition on the shortcut.
        assert_eq!(handler.mode, Mode::Normal);
    }

    #[test]
    fn leader_x_o_returns_session_switch_last() {
        // The `x o` leader path (Session group -> last session) also resolves
        // to the client-side SessionSwitchLast action.
        let mut handler = InputHandler::with_defaults();

        // Ctrl-a enters Command mode.
        let _ = handler.handle_key(ctrl_key('a'));
        assert_eq!(handler.mode, Mode::Command);
        // 'x' opens the Session group (which-key popup).
        let group = handler.handle_key(char_key('x'));
        assert!(matches!(group, InputAction::ShowWhichKey { .. }));
        // 'o' resolves the leaf.
        let action = handler.handle_key(char_key('o'));
        assert_eq!(action, InputAction::SessionSwitchLast);
    }

    #[test]
    fn command_palette_esc_returns_to_normal() {
        // The palette is opened from Command mode via `:`. Esc must land in
        // NORMAL (not the which-key COMMAND popup), and the pending chord must
        // be cleared so the next key is a plain keystroke rather than a group
        // binding (regression: Esc then `s` used to enter search).
        let mut handler = InputHandler::with_defaults();
        handler.mode = Mode::CommandPalette;
        handler.command_palette = Some(CommandPaletteState::new());

        let action = handler.handle_key(esc_key());
        assert_eq!(handler.mode, Mode::Normal);
        assert_eq!(action, InputAction::CommandPaletteClose);
        assert!(handler.command_palette.is_none());

        // A following `s` is now a normal keystroke, not a which-key group.
        let next = handler.handle_key(char_key('s'));
        assert!(!matches!(next, InputAction::ShowWhichKey { .. }));
    }

    #[test]
    fn command_to_visual_on_v() {
        let mut handler = InputHandler::with_defaults();
        handler.mode = Mode::Command;

        let action = handler.handle_key(char_key('v'));
        assert_eq!(handler.mode, Mode::Visual);
        assert_eq!(action, InputAction::ModeChanged(Mode::Visual));
    }

    #[test]
    fn visual_to_normal_on_esc() {
        let mut handler = InputHandler::with_defaults();
        handler.enter_visual_mode(24, 1000);

        let action = handler.handle_key(esc_key());
        assert_eq!(handler.mode, Mode::Normal);
        assert_eq!(action, InputAction::ModeChanged(Mode::Normal));
        assert!(handler.visual_state.is_none());
    }

    // -- Normal mode --------------------------------------------------------

    #[test]
    fn normal_sends_char_to_pty() {
        let mut handler = InputHandler::with_defaults();
        let action = handler.handle_key(char_key('a'));
        assert_eq!(action, InputAction::SendToPty(b"a".to_vec()));
    }

    #[test]
    fn normal_sends_enter_to_pty() {
        let mut handler = InputHandler::with_defaults();
        let action = handler.handle_key(enter_key());
        assert_eq!(action, InputAction::SendToPty(vec![b'\r']));
    }

    #[test]
    fn normal_sends_ctrl_c_to_pty() {
        let mut handler = InputHandler::with_defaults();
        let key = make_key(KeyCode::Char('c'), KeyModifiers::CONTROL);
        let action = handler.handle_key(key);
        assert_eq!(action, InputAction::SendToPty(vec![0x03]));
    }

    #[test]
    fn normal_sends_arrow_keys() {
        let mut handler = InputHandler::with_defaults();
        let action = handler.handle_key(make_key(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(action, InputAction::SendToPty(vec![0x1b, b'[', b'A']));
    }

    #[test]
    fn normal_leader_enters_command() {
        let mut handler = InputHandler::with_defaults();
        assert_eq!(handler.mode, Mode::Normal);
        // Ctrl-a is the default leader. Now shows which-key popup at root.
        let action = handler.handle_key(ctrl_key('a'));
        assert_eq!(handler.mode, Mode::Command);
        assert!(matches!(action, InputAction::ShowWhichKey { .. }));
    }

    #[test]
    fn normal_non_leader_ctrl_passes_to_pty() {
        let mut handler = InputHandler::with_defaults();
        // Ctrl-b is not the leader, should pass through.
        let action = handler.handle_key(ctrl_key('b'));
        assert_eq!(action, InputAction::SendToPty(vec![0x02]));
        assert_eq!(handler.mode, Mode::Normal);
    }

    // -- Command mode keybinding sequences ----------------------------------

    #[test]
    fn command_mode_group_shows_which_key() {
        let mut handler = InputHandler::with_defaults();
        handler.mode = Mode::Command;

        let action = handler.handle_key(char_key('t'));
        match action {
            InputAction::ShowWhichKey { label, entries, .. } => {
                assert_eq!(label, "Tab");
                assert!(!entries.is_empty());
            }
            other => panic!("expected ShowWhichKey, got {other:?}"),
        }
    }

    #[test]
    fn command_mode_full_sequence_executes() {
        let mut handler = InputHandler::with_defaults();
        handler.mode = Mode::Command;

        // Press 't' to enter tab group.
        let _ = handler.handle_key(char_key('t'));
        // Press 'n' to execute tab:new. Default is action chain ["TabNew", "EnterNormal"].
        let action = handler.handle_key(char_key('n'));
        // The chain should execute TabNew and transition to Normal.
        assert_eq!(action, InputAction::Execute(RemuxCommand::TabNew));
        assert_eq!(handler.mode, Mode::Normal);
    }

    #[test]
    fn command_mode_esc_cancels_partial_sequence() {
        let mut handler = InputHandler::with_defaults();
        handler.mode = Mode::Command;

        // Enter a group.
        let _ = handler.handle_key(char_key('t'));
        // Press Esc to cancel and return to Normal.
        let action = handler.handle_key(esc_key());
        assert_eq!(action, InputAction::ModeChanged(Mode::Normal));
        assert!(handler.keybinding_state.is_at_root());
        assert_eq!(handler.mode, Mode::Normal);
    }

    #[test]
    fn command_mode_unknown_key_resets() {
        let mut handler = InputHandler::with_defaults();
        handler.mode = Mode::Command;

        // An unbound key aborts the chord back to Normal (rather than staying
        // in Command mode and swallowing the next keypress).
        let action = handler.handle_key(char_key('q'));
        assert_eq!(action, InputAction::ModeChanged(Mode::Normal));
        assert_eq!(handler.mode, Mode::Normal);
        assert!(handler.keybinding_state.is_at_root());
    }

    #[test]
    fn leader_then_unbound_key_returns_to_normal_and_next_key_passes_through() {
        // Regression: leader + <unbound key> used to leave the handler stuck in
        // Command mode, silently swallowing the following keypress.
        let mut handler = InputHandler::with_defaults();
        assert_eq!(handler.mode, Mode::Normal);

        // Press the leader (Ctrl-a) to enter Command mode.
        let action = handler.handle_key(ctrl_key('a'));
        assert_eq!(handler.mode, Mode::Command);
        assert!(matches!(action, InputAction::ShowWhichKey { .. }));

        // Press 'q', which has no binding at root -- should abort back to Normal.
        let action = handler.handle_key(char_key('q'));
        assert_eq!(action, InputAction::ModeChanged(Mode::Normal));
        assert_eq!(handler.mode, Mode::Normal);

        // The next ordinary key must be forwarded to the PTY, not swallowed.
        let action = handler.handle_key(char_key('x'));
        assert_eq!(action, InputAction::SendToPty(b"x".to_vec()));
    }

    #[test]
    fn command_mode_esc_at_root_returns_to_normal() {
        let mut handler = InputHandler::with_defaults();
        handler.mode = Mode::Command;

        let action = handler.handle_key(esc_key());
        assert_eq!(handler.mode, Mode::Normal);
        assert_eq!(action, InputAction::ModeChanged(Mode::Normal));
    }

    #[test]
    fn command_mode_esc_at_any_depth_returns_to_normal() {
        let mut handler = InputHandler::with_defaults();
        handler.mode = Mode::Command;

        // Enter a group.
        let _ = handler.handle_key(char_key('t'));
        // Esc should return to Normal even from inside a group.
        let action = handler.handle_key(esc_key());
        assert_eq!(handler.mode, Mode::Normal);
        assert_eq!(action, InputAction::ModeChanged(Mode::Normal));
        assert!(handler.keybinding_state.is_at_root());
    }

    // -- Action chain tests -------------------------------------------------

    #[test]
    fn action_chain_single_command() {
        let mut handler = InputHandler::with_defaults();
        handler.mode = Mode::Command;

        // Session detach is a single action (no EnterNormal in chain).
        // Session group is now under 'x'.
        let _ = handler.handle_key(char_key('x'));
        let action = handler.handle_key(char_key('d'));
        assert_eq!(action, InputAction::Execute(RemuxCommand::SessionDetach));
        // Should stay in Command mode since no EnterNormal in chain.
        assert_eq!(handler.mode, Mode::Command);
    }

    #[test]
    fn action_chain_with_enter_normal() {
        let mut handler = InputHandler::with_defaults();
        handler.mode = Mode::Command;

        // Tab new has chain ["TabNew", "EnterNormal"].
        let _ = handler.handle_key(char_key('t'));
        let action = handler.handle_key(char_key('n'));
        assert_eq!(action, InputAction::Execute(RemuxCommand::TabNew));
        assert_eq!(handler.mode, Mode::Normal);
    }

    #[test]
    fn leader_leader_sends_raw_key() {
        let mut handler = InputHandler::with_defaults();
        // Manually add leader-leader binding (Ctrl-a = 'a' with ctrl).
        // In the default tree, we need to insert the leader-leader binding.
        handler.keybinding_tree.root.insert(
            TreeKey::Char('a'),
            crate::config::keybindings::KeyNode::Leaf {
                label: "send leader".to_string(),
                action: vec!["SendKey Ctrl-a".to_string(), "EnterNormal".to_string()],
            },
        );
        handler.mode = Mode::Command;

        // Press 'a' (the leader char without modifiers, which is how it's
        // looked up in the tree).
        let action = handler.handle_key(char_key('a'));
        // Should send the raw Ctrl-a byte (0x01) and switch to normal.
        assert_eq!(
            action,
            InputAction::Execute(RemuxCommand::SendKey(vec![0x01]))
        );
        assert_eq!(handler.mode, Mode::Normal);
    }

    // -- Visual mode --------------------------------------------------------

    #[test]
    fn visual_mode_j_scrolls_down() {
        let mut handler = InputHandler::with_defaults();
        handler.enter_visual_mode(24, 100);

        let action = handler.handle_key(char_key('j'));
        assert!(matches!(action, InputAction::VisualScroll { .. }));
    }

    #[test]
    fn visual_mode_k_scrolls_up() {
        let mut handler = InputHandler::with_defaults();
        handler.enter_visual_mode(24, 100);
        // Move cursor to top first, then scroll.
        for _ in 0..24 {
            handler.handle_key(char_key('k'));
        }
        let action = handler.handle_key(char_key('k'));
        assert!(matches!(action, InputAction::VisualScroll { .. }));
    }

    #[test]
    fn visual_mode_gg_jumps_to_top() {
        let mut handler = InputHandler::with_defaults();
        handler.enter_visual_mode(24, 100);

        let action = handler.handle_key(char_key('g'));
        assert_eq!(action, InputAction::None); // pending
        let action = handler.handle_key(char_key('g'));
        match action {
            InputAction::VisualScroll { offset } => {
                // Should be at max offset.
                assert_eq!(offset, 76); // 100 - 24
            }
            other => panic!("expected VisualScroll, got {other:?}"),
        }
    }

    #[test]
    fn visual_mode_big_g_jumps_to_bottom() {
        let mut handler = InputHandler::with_defaults();
        handler.enter_visual_mode(24, 100);
        // First jump to top.
        handler.handle_key(char_key('g'));
        handler.handle_key(char_key('g'));
        // Then jump to bottom.
        let action = handler.handle_key(char_key('G'));
        match action {
            InputAction::VisualScroll { offset } => {
                assert_eq!(offset, 0);
            }
            other => panic!("expected VisualScroll, got {other:?}"),
        }
    }

    #[test]
    fn visual_mode_ctrl_d_half_page_down() {
        let mut handler = InputHandler::with_defaults();
        handler.enter_visual_mode(24, 100);
        // First scroll up.
        handler.handle_key(char_key('g'));
        handler.handle_key(char_key('g'));
        let action = handler.handle_key(ctrl_key('d'));
        assert!(matches!(action, InputAction::VisualScroll { .. }));
    }

    #[test]
    fn visual_mode_ctrl_u_half_page_up() {
        let mut handler = InputHandler::with_defaults();
        handler.enter_visual_mode(24, 100);
        let action = handler.handle_key(ctrl_key('u'));
        assert!(matches!(action, InputAction::VisualScroll { .. }));
    }

    #[test]
    fn visual_mode_y_yanks() {
        let mut handler = InputHandler::with_defaults();
        handler.enter_visual_mode(24, 100);
        let action = handler.handle_key(char_key('y'));
        assert_eq!(action, InputAction::YankToClipboard(String::new()));
    }

    #[test]
    fn visual_mode_slash_opens_search() {
        let mut handler = InputHandler::with_defaults();
        handler.enter_visual_mode(24, 100);
        let action = handler.handle_key(char_key('/'));
        // In-visual '/' now opens a working typed-search prompt (Search mode
        // with a fresh SearchState), rather than being a dead key.
        assert_eq!(action, InputAction::ModeChanged(Mode::Search));
        assert_eq!(handler.mode, Mode::Search);
        assert!(handler.search_state.is_some());
    }

    #[test]
    fn visual_mode_e_opens_editor() {
        let mut handler = InputHandler::with_defaults();
        handler.enter_visual_mode(24, 100);
        let action = handler.handle_key(char_key('e'));
        assert_eq!(action, InputAction::EditInEditor);
    }

    #[test]
    fn visual_mode_v_toggles_char_selection() {
        let mut handler = InputHandler::with_defaults();
        handler.enter_visual_mode(24, 100);
        handler.handle_key(char_key('v'));
        assert_eq!(
            handler.visual_state.as_ref().unwrap().selection_mode,
            SelectionMode::Character
        );
        handler.handle_key(char_key('v'));
        assert_eq!(
            handler.visual_state.as_ref().unwrap().selection_mode,
            SelectionMode::None
        );
    }

    #[test]
    fn visual_mode_big_v_toggles_line_selection() {
        let mut handler = InputHandler::with_defaults();
        handler.enter_visual_mode(24, 100);
        handler.handle_key(char_key('V'));
        assert_eq!(
            handler.visual_state.as_ref().unwrap().selection_mode,
            SelectionMode::Line
        );
    }

    #[test]
    fn visual_mode_space_toggles_char_selection() {
        let mut handler = InputHandler::with_defaults();
        handler.enter_visual_mode(24, 100);
        // Space is an alias for 'v'.
        handler.handle_key(char_key(' '));
        assert_eq!(
            handler.visual_state.as_ref().unwrap().selection_mode,
            SelectionMode::Character
        );
        handler.handle_key(char_key(' '));
        assert_eq!(
            handler.visual_state.as_ref().unwrap().selection_mode,
            SelectionMode::None
        );
    }

    #[test]
    fn visual_mode_match_nav_keys_advance_and_report() {
        let mut handler = InputHandler::with_defaults();
        handler.enter_visual_mode(24, 100);
        // Search lands on the bottom-most match (last index).
        if let Some(vs) = handler.visual_state.as_mut() {
            vs.search_matches = vec![(0, 0), (5, 3), (10, 7)];
            vs.current_match = vs.search_matches.len() - 1;
        }
        assert_eq!(handler.visual_state.as_ref().unwrap().current_match, 2);
        // 'n' -> move UP (decrement toward older/top), returns VisualMatchNav.
        let action = handler.handle_key(char_key('n'));
        assert_eq!(action, InputAction::VisualMatchNav);
        assert_eq!(handler.visual_state.as_ref().unwrap().current_match, 1);
        // 'p' -> move DOWN (increment toward newer/bottom).
        let action = handler.handle_key(char_key('p'));
        assert_eq!(action, InputAction::VisualMatchNav);
        assert_eq!(handler.visual_state.as_ref().unwrap().current_match, 2);
        // 'p' again wraps to the top-most match (increment past the end).
        let action = handler.handle_key(char_key('p'));
        assert_eq!(action, InputAction::VisualMatchNav);
        assert_eq!(handler.visual_state.as_ref().unwrap().current_match, 0);
        // 'N' behaves like 'p' (move DOWN); wraps back to the bottom-most.
        let action = handler.handle_key(char_key('N'));
        assert_eq!(action, InputAction::VisualMatchNav);
        assert_eq!(handler.visual_state.as_ref().unwrap().current_match, 1);
    }

    #[test]
    fn visual_mode_escape_clears_search_state() {
        let mut handler = InputHandler::with_defaults();
        handler.search_state = Some(SearchState::new());
        handler.enter_visual_mode(24, 100);
        let action = handler.handle_key(esc_key());
        assert_eq!(action, InputAction::ModeChanged(Mode::Normal));
        assert!(handler.visual_state.is_none());
        assert!(handler.search_state.is_none());
        assert!(!handler.pending_g);
    }

    #[test]
    fn search_mode_escape_clears_all_state() {
        // Escape from the Prompt phase returns to Normal and clears state.
        let mut handler = InputHandler::with_defaults();
        handler.mode = Mode::Search;
        handler.search_state = Some(SearchState::new());
        let action = handler.handle_key(esc_key());
        assert_eq!(action, InputAction::SearchCancel);
        assert_eq!(handler.mode, Mode::Normal);
        assert!(handler.search_state.is_none());
        assert!(handler.visual_state.is_none());

        // Escape from the Navigation phase (search->visual landing kept both
        // states) clears search AND visual state.
        let mut handler = InputHandler::with_defaults();
        handler.mode = Mode::Search;
        let mut ss = SearchState::new();
        ss.phase = SearchPhase::Navigation;
        handler.search_state = Some(ss);
        handler.enter_visual_mode(24, 100);
        handler.mode = Mode::Search;
        let action = handler.handle_key(esc_key());
        assert_eq!(action, InputAction::SearchCancel);
        assert_eq!(handler.mode, Mode::Normal);
        assert!(handler.search_state.is_none());
        assert!(handler.visual_state.is_none());
    }

    #[test]
    fn visual_mode_h_moves_cursor_left() {
        let mut handler = InputHandler::with_defaults();
        handler.enter_visual_mode(24, 100);
        // Move right first, then left.
        handler.handle_key(char_key('l'));
        handler.handle_key(char_key('l'));
        let vs = handler.visual_state.as_ref().unwrap();
        assert_eq!(vs.cursor_col, 2);

        handler.handle_key(char_key('h'));
        let vs = handler.visual_state.as_ref().unwrap();
        assert_eq!(vs.cursor_col, 1);
    }

    #[test]
    fn visual_mode_l_moves_cursor_right() {
        let mut handler = InputHandler::with_defaults();
        handler.enter_visual_mode(24, 100);

        let action = handler.handle_key(char_key('l'));
        assert!(matches!(action, InputAction::VisualScroll { .. }));
        let vs = handler.visual_state.as_ref().unwrap();
        assert_eq!(vs.cursor_col, 1);
    }

    #[test]
    fn visual_mode_h_clamps_at_zero() {
        let mut handler = InputHandler::with_defaults();
        handler.enter_visual_mode(24, 100);

        // Already at col 0, moving left should stay at 0.
        handler.handle_key(char_key('h'));
        let vs = handler.visual_state.as_ref().unwrap();
        assert_eq!(vs.cursor_col, 0);
    }

    #[test]
    fn visual_mode_v_returns_visual_scroll() {
        let mut handler = InputHandler::with_defaults();
        handler.enter_visual_mode(24, 100);
        let action = handler.handle_key(char_key('v'));
        // Should return VisualScroll so the overlay gets redrawn.
        assert!(matches!(action, InputAction::VisualScroll { .. }));
    }

    #[test]
    fn visual_mode_big_v_returns_visual_scroll() {
        let mut handler = InputHandler::with_defaults();
        handler.enter_visual_mode(24, 100);
        let action = handler.handle_key(char_key('V'));
        assert!(matches!(action, InputAction::VisualScroll { .. }));
    }

    #[test]
    fn visual_mode_slash_opens_search_prompt() {
        let mut handler = InputHandler::with_defaults();
        handler.enter_visual_mode(24, 100);
        let action = handler.handle_key(char_key('/'));
        // Pressing '/' in Visual mode must open a working typed-search prompt:
        // switch to Search mode and create a fresh SearchState in the Prompt
        // phase so the query-typing flow runs. On submit, the completion path
        // lands back in Visual mode at the bottom-most match.
        assert_eq!(handler.mode, Mode::Search);
        let ss = handler
            .search_state
            .as_ref()
            .expect("'/' in Visual mode must create a SearchState");
        assert_eq!(ss.phase, SearchPhase::Prompt);
        assert!(ss.query_buffer.is_empty());
        assert!(matches!(action, InputAction::ModeChanged(Mode::Search)));
    }

    #[test]
    fn visual_mode_slash_then_typing_builds_query() {
        // The in-visual '/' must route into the same query-typing input flow
        // Normal-mode search uses: subsequent characters append to the buffer.
        let mut handler = InputHandler::with_defaults();
        handler.enter_visual_mode(24, 100);
        handler.handle_key(char_key('/'));
        handler.handle_key(char_key('f'));
        handler.handle_key(char_key('o'));
        handler.handle_key(char_key('o'));
        let ss = handler.search_state.as_ref().unwrap();
        assert_eq!(ss.query_buffer, "foo");
        assert_eq!(ss.phase, SearchPhase::Prompt);
    }

    #[test]
    fn search_landing_reports_bottom_match_one_based() {
        // On search completion the client lands on the bottom-most match:
        // current_match = matches.len() - 1 (0-based). The wire value stays
        // 0-based -- BOTH display sites (status bar compositor and the search
        // prompt) render `current + 1` -- so the shown count is len/len.
        // Adding +1 to the wire value here would double-count to (len+1)/len.
        let lines = vec![
            "alpha match".to_string(),
            "beta".to_string(),
            "gamma match".to_string(),
        ];
        let matches = SearchState::compute_matches(&lines, "match");
        assert_eq!(matches.len(), 2);
        let current_match = matches.len().saturating_sub(1); // landing target
        assert_eq!(current_match, 1); // 0-based bottom-most
                                      // Display layer renders `current + 1`, giving a 1-based len/len.
        assert_eq!((current_match + 1, matches.len()), (2, 2));
    }

    // -- VisualState unit tests ---------------------------------------------

    #[test]
    fn visual_state_cursor_left_clamps() {
        let mut vs = VisualState::new(24, 100);
        assert_eq!(vs.cursor_col, 0);
        vs.cursor_left();
        assert_eq!(vs.cursor_col, 0);
    }

    #[test]
    fn visual_state_cursor_right_clamps() {
        let mut vs = VisualState::with_cols(24, 100, 10);
        for _ in 0..20 {
            vs.cursor_right(vs.visible_cols);
        }
        assert_eq!(vs.cursor_col, 9); // max_col - 1
    }

    #[test]
    fn visual_state_selection_range_char() {
        let mut vs = VisualState::new(24, 24);
        vs.start_char_selection();
        // Cursor starts at bottom-right-ish position.
        let start_pos = vs.scrollback_cursor_pos();
        assert!(vs.selection_start.is_some());

        // Move cursor down (should stay at bottom since we're already there).
        vs.cursor_col = 5;
        let range = vs.selection_range();
        assert!(range.is_some());
        let ((sr, sc), (er, ec)) = range.unwrap();
        assert_eq!(sr, start_pos.0);
        assert_eq!(sc, start_pos.1);
        assert_eq!(er, start_pos.0); // same row
        assert_eq!(ec, 5);
    }

    #[test]
    fn visual_state_selection_range_none_when_no_selection() {
        let vs = VisualState::new(24, 100);
        assert!(vs.selection_range().is_none());
    }

    #[test]
    fn visual_state_selection_range_orders_correctly() {
        let mut vs = VisualState::new(24, 48);
        // Move cursor to middle, start selection, then move up.
        vs.cursor_row = 12;
        vs.cursor_col = 5;
        vs.start_char_selection();
        let start_pos = vs.scrollback_cursor_pos();

        // Move cursor up.
        vs.cursor_row = 5;
        vs.cursor_col = 2;
        let end_pos = vs.scrollback_cursor_pos();

        let range = vs.selection_range();
        assert!(range.is_some());
        let ((sr, sc), (er, ec)) = range.unwrap();
        // Should be ordered: end_pos (row 5) < start_pos (row 12).
        assert_eq!((sr, sc), (end_pos.0, end_pos.1));
        assert_eq!((er, ec), (start_pos.0, start_pos.1));
    }

    #[test]
    fn visual_state_scroll_up_clamps() {
        let mut vs = VisualState::new(24, 30);
        vs.scroll_up(100);
        assert_eq!(vs.scroll_offset, 6); // max = 30 - 24
    }

    #[test]
    fn visual_state_scroll_down_clamps() {
        let mut vs = VisualState::new(24, 30);
        vs.scroll_down(100);
        assert_eq!(vs.scroll_offset, 0);
    }

    // Mirrors the VisualScroll delta computation in `run_client_loop`: the
    // ScrollDelta sent to the server is the CHANGE in `vs.scroll_offset`
    // (lines-from-bottom) against the baseline captured on entry / last move.
    fn visual_scroll_delta(new_offset: usize, last_offset: usize) -> i32 {
        new_offset as i32 - last_offset as i32
    }

    #[test]
    fn visual_scroll_delta_zero_for_in_view_move_off_screen_landing() {
        // Reproduces the off-screen search-landing bug: land deep in scrollback
        // (large offset), then move the cursor while it stays within the visible
        // pane. `scroll_offset` must not change, so the emitted delta is 0 (no
        // ScrollDelta -> no viewport jump).
        let mut vs = VisualState::new(24, 10_000);
        // Simulate a landing deep in scrollback with the cursor mid-pane.
        vs.scroll_offset = 5_000;
        vs.cursor_row = 12; // not at an edge -> move stays in view
        let baseline = vs.scroll_offset; // last_visual_scroll captured at landing

        vs.cursor_up(); // in-view move: only cursor_row changes
        assert_eq!(vs.scroll_offset, 5_000, "in-view move must not scroll");
        assert_eq!(visual_scroll_delta(vs.scroll_offset, baseline), 0);

        vs.cursor_down(); // still in view
        assert_eq!(vs.scroll_offset, 5_000);
        assert_eq!(visual_scroll_delta(vs.scroll_offset, baseline), 0);
    }

    #[test]
    fn visual_scroll_delta_positive_when_moving_up_past_top() {
        // At the top edge, cursor_up scrolls the view one line further back.
        // vs.scroll_offset increases -> positive delta == ScrollDelta up/back.
        let mut vs = VisualState::new(24, 10_000);
        vs.scroll_offset = 5_000;
        vs.cursor_row = 0; // at the top edge
        let baseline = vs.scroll_offset;

        vs.cursor_up(); // pushes the view up by one line
        assert_eq!(vs.scroll_offset, 5_001);
        assert_eq!(visual_scroll_delta(vs.scroll_offset, baseline), 1);
    }

    #[test]
    fn visual_scroll_delta_negative_when_moving_down_past_bottom() {
        // At the bottom edge, cursor_down scrolls the view forward one line.
        // vs.scroll_offset decreases -> negative delta == ScrollDelta down/forward.
        let mut vs = VisualState::new(24, 10_000);
        vs.scroll_offset = 5_000;
        vs.cursor_row = vs.visible_rows - 1; // at the bottom edge
        let baseline = vs.scroll_offset;

        vs.cursor_down();
        assert_eq!(vs.scroll_offset, 4_999);
        assert_eq!(visual_scroll_delta(vs.scroll_offset, baseline), -1);
    }

    #[test]
    fn visual_state_search_match_navigation() {
        let mut vs = VisualState::new(24, 100);
        vs.search_matches = vec![(0, 0), (5, 3), (10, 7)];
        vs.current_match = 0;

        vs.next_match();
        assert_eq!(vs.current_match, 1);
        vs.next_match();
        assert_eq!(vs.current_match, 2);
        vs.next_match();
        assert_eq!(vs.current_match, 0); // wraps

        vs.prev_match();
        assert_eq!(vs.current_match, 2); // wraps back
    }

    // -- Key event to bytes -------------------------------------------------

    #[test]
    fn key_to_bytes_regular_char() {
        let key = KeyEvent {
            code: KeyCode::Char('x'),
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Press,
            state: crossterm::event::KeyEventState::NONE,
        };
        assert_eq!(key_event_to_bytes(&key, false), Some(b"x".to_vec()));
    }

    #[test]
    fn key_to_bytes_alt_char() {
        let key = KeyEvent {
            code: KeyCode::Char('x'),
            modifiers: KeyModifiers::ALT,
            kind: KeyEventKind::Press,
            state: crossterm::event::KeyEventState::NONE,
        };
        assert_eq!(key_event_to_bytes(&key, false), Some(vec![0x1b, b'x']));
    }

    #[test]
    fn key_to_bytes_function_keys() {
        let key = KeyEvent {
            code: KeyCode::F(1),
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Press,
            state: crossterm::event::KeyEventState::NONE,
        };
        assert_eq!(
            key_event_to_bytes(&key, false),
            Some(vec![0x1b, b'O', b'P'])
        );
    }

    #[test]
    fn key_to_bytes_backspace() {
        let key = KeyEvent {
            code: KeyCode::Backspace,
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Press,
            state: crossterm::event::KeyEventState::NONE,
        };
        assert_eq!(key_event_to_bytes(&key, false), Some(vec![0x7f]));
    }

    #[test]
    fn key_to_bytes_unicode() {
        let key = KeyEvent {
            code: KeyCode::Char('\u{00e9}'),
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Press,
            state: crossterm::event::KeyEventState::NONE,
        };
        let bytes = key_event_to_bytes(&key, false).unwrap();
        assert_eq!(bytes, "\u{00e9}".as_bytes());
    }

    /// Build a key event for the encoder tests.
    fn kb(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent {
            code,
            modifiers,
            kind: KeyEventKind::Press,
            state: crossterm::event::KeyEventState::NONE,
        }
    }

    #[test]
    fn key_to_bytes_shift_tab() {
        // Terminals report Shift+Tab either as BackTab or -- under CSI-u -- as
        // Tab carrying SHIFT. Both have to come out as CSI Z, and plain Tab
        // must stay a bare HT.
        assert_eq!(
            key_event_to_bytes(&kb(KeyCode::BackTab, KeyModifiers::SHIFT), false),
            Some(b"\x1b[Z".to_vec())
        );
        assert_eq!(
            key_event_to_bytes(&kb(KeyCode::Tab, KeyModifiers::SHIFT), false),
            Some(b"\x1b[Z".to_vec())
        );
        assert_eq!(
            key_event_to_bytes(&kb(KeyCode::Tab, KeyModifiers::NONE), false),
            Some(b"\t".to_vec())
        );
    }

    #[test]
    fn key_to_bytes_modified_cursor_keys() {
        assert_eq!(
            key_event_to_bytes(&kb(KeyCode::Right, KeyModifiers::CONTROL), false),
            Some(b"\x1b[1;5C".to_vec())
        );
        assert_eq!(
            key_event_to_bytes(&kb(KeyCode::Down, KeyModifiers::SHIFT), false),
            Some(b"\x1b[1;2B".to_vec())
        );
        // Alt folds into the modifier parameter rather than prefixing an ESC.
        assert_eq!(
            key_event_to_bytes(&kb(KeyCode::Up, KeyModifiers::ALT), false),
            Some(b"\x1b[1;3A".to_vec())
        );
    }

    #[test]
    fn key_to_bytes_cursor_keys_application_mode() {
        // A modified cursor key never uses SS3, even in application-cursor mode.
        assert_eq!(
            key_event_to_bytes(&kb(KeyCode::Up, KeyModifiers::CONTROL), true),
            Some(b"\x1b[1;5A".to_vec())
        );
        assert_eq!(
            key_event_to_bytes(&kb(KeyCode::Up, KeyModifiers::NONE), true),
            Some(b"\x1bOA".to_vec())
        );
    }

    #[test]
    fn key_to_bytes_modified_tilde_keys() {
        assert_eq!(
            key_event_to_bytes(&kb(KeyCode::PageUp, KeyModifiers::CONTROL), false),
            Some(b"\x1b[5;5~".to_vec())
        );
        assert_eq!(
            key_event_to_bytes(&kb(KeyCode::PageUp, KeyModifiers::NONE), false),
            Some(b"\x1b[5~".to_vec())
        );
    }

    #[test]
    fn key_to_bytes_modified_function_keys() {
        // F1-F4 keep SS3 unmodified and switch to the CSI form when modified;
        // F5+ are tilde keys either way.
        assert_eq!(
            key_event_to_bytes(&kb(KeyCode::F(3), KeyModifiers::SHIFT), false),
            Some(b"\x1b[1;2R".to_vec())
        );
        assert_eq!(
            key_event_to_bytes(&kb(KeyCode::F(3), KeyModifiers::NONE), false),
            Some(b"\x1bOR".to_vec())
        );
        assert_eq!(
            key_event_to_bytes(&kb(KeyCode::F(5), KeyModifiers::SHIFT), false),
            Some(b"\x1b[15;2~".to_vec())
        );
        // Above F12 there is no sequence to send, modified or not.
        assert_eq!(
            key_event_to_bytes(&kb(KeyCode::F(13), KeyModifiers::NONE), false),
            Option::None
        );
        assert_eq!(
            key_event_to_bytes(&kb(KeyCode::F(13), KeyModifiers::CONTROL), false),
            Option::None
        );
    }

    #[test]
    fn bound_keys_win_over_the_pty_encoder() {
        // Regression guard for the constraint that the modifier-encoding change
        // must not break any existing keybinding. `handle_normal_key` consults
        // the shortcut bindings and the leader key BEFORE `key_event_to_bytes`,
        // so the encoder is a fallthrough for UNBOUND keys only -- binding a key
        // whose encoding changed must still run the command, never send bytes.
        let mut handler = InputHandler::with_defaults();
        let value: toml::Value = concat!(
            "\"Ctrl-Right\" = \"PaneSplitVertical\"\n",
            "\"Alt-Up\" = \"PaneFocusUp\"\n",
            "\"Shift-Tab\" = \"TabPrev\"\n",
        )
        .parse()
        .unwrap();
        let shortcuts = ShortcutBindings::from_toml(&value).unwrap();
        handler.reload_keybindings(
            KeybindingTree::default(),
            ctrl_key('a'),
            shortcuts,
            SessionManagerBindings::default(),
        );

        assert_eq!(
            handler.handle_key(make_key(KeyCode::Right, KeyModifiers::CONTROL)),
            InputAction::Execute(RemuxCommand::PaneSplitVertical)
        );
        assert_eq!(
            handler.handle_key(make_key(KeyCode::Up, KeyModifiers::ALT)),
            InputAction::Execute(RemuxCommand::PaneFocusUp)
        );
        // Shift-Tab is BackTab+SHIFT once parsed, which is the arm the fix added.
        assert_eq!(
            handler.handle_key(make_key(KeyCode::BackTab, KeyModifiers::SHIFT)),
            InputAction::Execute(RemuxCommand::TabPrev)
        );
        // Pre-existing asymmetry, pinned so it stays visible: a terminal using
        // the CSI-u form reports Shift+Tab as Tab+SHIFT, and `NormalizedKeyEvent`
        // does not fold that into BackTab -- so the binding above does not match
        // it and the key falls through to the encoder. That was true before the
        // encoder change too (it fell through as a bare HT); closing it means
        // normalizing in `src/config/keybindings.rs`, so update this assert if
        // that ever happens.
        assert_eq!(
            handler.handle_key(make_key(KeyCode::Tab, KeyModifiers::SHIFT)),
            InputAction::SendToPty(b"\x1b[Z".to_vec())
        );
        // The leader still wins too, and an unbound sibling still reaches the
        // encoder -- so the precedence above is real, not a dead lookup.
        assert!(matches!(
            handler.handle_key(ctrl_key('a')),
            InputAction::ShowWhichKey { .. }
        ));
        handler.mode = Mode::Normal;
        assert_eq!(
            handler.handle_key(make_key(KeyCode::Left, KeyModifiers::CONTROL)),
            InputAction::SendToPty(b"\x1b[1;5D".to_vec())
        );
    }

    // -- Normal mode passes all non-leader keys -------------------------

    fn alt_key(c: char) -> KeyEvent {
        make_key(KeyCode::Char(c), KeyModifiers::ALT)
    }

    #[test]
    fn normal_alt_keys_intercept_bindings() {
        let mut handler = InputHandler::with_defaults();
        assert_eq!(handler.mode, Mode::Normal);
        // Alt-h is intercepted by default shortcut bindings (PaneFocusLeft).
        let action = handler.handle_key(alt_key('h'));
        assert_eq!(action, InputAction::Execute(RemuxCommand::PaneFocusLeft));
        assert_eq!(handler.mode, Mode::Normal);
    }

    /// The key event crossterm decodes `ESC [107;9u` and `ESC [108;9u` into:
    /// the codepoint as the character and modifier 9 as `SUPER` alone.
    fn csi_u_super(c: char) -> KeyEvent {
        make_key(KeyCode::Char(c), KeyModifiers::SUPER)
    }

    #[test]
    fn cmd_k_and_cmd_l_run_the_clears() {
        let mut handler = InputHandler::with_defaults();
        assert_eq!(
            handler.handle_key(csi_u_super('k')),
            InputAction::Execute(RemuxCommand::PaneClearScrollback)
        );
        assert_eq!(
            handler.handle_key(csi_u_super('l')),
            InputAction::Execute(RemuxCommand::PaneClear)
        );
        assert_eq!(handler.mode, Mode::Normal);
    }

    #[test]
    fn prefix_p_c_clears_the_pane_and_its_scrollback() {
        let mut handler = InputHandler::with_defaults();
        handler.handle_key(make_key(KeyCode::Char('a'), KeyModifiers::CONTROL));
        handler.handle_key(make_key(KeyCode::Char('p'), KeyModifiers::NONE));
        assert_eq!(
            handler.handle_key(make_key(KeyCode::Char('c'), KeyModifiers::NONE)),
            InputAction::Execute(RemuxCommand::PaneClearScrollback)
        );
        assert_eq!(handler.mode, Mode::Normal);
    }

    #[test]
    fn normal_alt_keys_unbound_pass_to_pty() {
        let mut handler = InputHandler::with_defaults();
        assert_eq!(handler.mode, Mode::Normal);
        // Alt-w has no shortcut binding, so it passes through to PTY.
        let action = handler.handle_key(alt_key('w'));
        assert_eq!(action, InputAction::SendToPty(vec![0x1b, b'w']));
        assert_eq!(handler.mode, Mode::Normal);
    }

    #[test]
    fn normal_esc_passes_to_pty() {
        let mut handler = InputHandler::with_defaults();
        assert_eq!(handler.mode, Mode::Normal);
        // Esc is not the leader, should pass through.
        let action = handler.handle_key(esc_key());
        assert_eq!(action, InputAction::SendToPty(vec![0x1b]));
        assert_eq!(handler.mode, Mode::Normal);
    }

    // -- Sidebar which-key tests --------------------------------------------

    /// The `b` group's leaves must both fire the intent AND leave Command mode.
    /// A sidebar action that returned its intent without resetting the mode
    /// would toggle the sidebar and then eat the user's next keystroke as a
    /// which-key key -- and no `EnterNormal` in the binding could fix it,
    /// because `execute_action_chain` returns at the first client action.
    #[test]
    fn sidebar_group_leaves_fire_and_return_to_normal() {
        let expected = [
            ('h', SidebarIntent::Toggle(SidebarEdge::Left)),
            ('l', SidebarIntent::Toggle(SidebarEdge::Right)),
            ('j', SidebarIntent::Toggle(SidebarEdge::Bottom)),
            // The `SidebarFocus*` leaves have no default binding -- see
            // `sidebar_focus_actions_are_unbound_by_default_but_still_bindable`
            // in `config::keybindings`. Bound from config they still produce
            // `SidebarIntent::Focus`; the PTY harnesses bind them to `Alt-2`.
            ('b', SidebarIntent::Cycle),
        ];
        for (key, intent) in expected {
            let mut handler = InputHandler::with_defaults();
            handler.mode = Mode::Command;
            assert!(
                matches!(
                    handler.handle_key(char_key('b')),
                    InputAction::ShowWhichKey { ref label, .. } if label == "Sidebar"
                ),
                "'b' should open the Sidebar which-key menu"
            );
            assert_eq!(
                handler.handle_key(char_key(key)),
                InputAction::Sidebar(intent),
                "'b {key}'"
            );
            assert_eq!(handler.mode, Mode::Normal, "'b {key}' left Command mode on");
        }
    }

    // -- Rename overlay tests -----------------------------------------------

    #[test]
    fn rename_overlay_enter_confirms() {
        let mut handler = InputHandler::with_defaults();
        handler.mode = Mode::Command;
        // Simulate activating rename overlay for pane.
        handler.rename_overlay = Some(RenameOverlay {
            buffer: String::new(),
            cursor: 0,
            target: RenameTarget::Pane,
        });
        // Type some text.
        handler.handle_key(char_key('t'));
        handler.handle_key(char_key('e'));
        handler.handle_key(char_key('s'));
        handler.handle_key(char_key('t'));
        // Press Enter to confirm.
        let action = handler.handle_key(enter_key());
        assert_eq!(
            action,
            InputAction::Execute(RemuxCommand::PaneRename("test".to_string()))
        );
        assert!(handler.rename_overlay.is_none());
        assert_eq!(handler.mode, Mode::Normal);
    }

    #[test]
    fn rename_overlay_esc_cancels() {
        let mut handler = InputHandler::with_defaults();
        handler.rename_overlay = Some(RenameOverlay {
            buffer: "partial".to_string(),
            cursor: 7,
            target: RenameTarget::Tab,
        });
        let action = handler.handle_key(esc_key());
        assert_eq!(action, InputAction::ModeChanged(Mode::Normal));
        assert!(handler.rename_overlay.is_none());
    }

    #[test]
    fn rename_overlay_backspace_removes_char() {
        let mut handler = InputHandler::with_defaults();
        handler.rename_overlay = Some(RenameOverlay {
            buffer: "ab".to_string(),
            cursor: 2,
            target: RenameTarget::Pane,
        });
        let action = handler.handle_key(make_key(KeyCode::Backspace, KeyModifiers::NONE));
        assert_eq!(action, InputAction::RenameUpdate("a".to_string()));
        assert_eq!(handler.rename_overlay.as_ref().unwrap().buffer, "a");
    }

    // -- Protocol round-trip tests for new commands -------------------------

    #[test]
    fn round_trip_send_key() {
        use crate::protocol::decode_message_length;
        use crate::protocol::encode_message;
        let msg = crate::protocol::ClientMessage::Command(RemuxCommand::SendKey(vec![0x01]));
        let encoded = encode_message(&msg).unwrap();
        let len = decode_message_length(encoded[..4].try_into().unwrap());
        let decoded: crate::protocol::ClientMessage =
            serde_json::from_slice(&encoded[4..4 + len]).unwrap();
        match decoded {
            crate::protocol::ClientMessage::Command(RemuxCommand::SendKey(bytes)) => {
                assert_eq!(bytes, vec![0x01]);
            }
            other => panic!("unexpected variant: {other:?}"),
        }
    }

    #[test]
    fn round_trip_enter_normal() {
        use crate::protocol::decode_message_length;
        use crate::protocol::encode_message;
        let msg = crate::protocol::ClientMessage::Command(RemuxCommand::EnterNormal);
        let encoded = encode_message(&msg).unwrap();
        let len = decode_message_length(encoded[..4].try_into().unwrap());
        let decoded: crate::protocol::ClientMessage =
            serde_json::from_slice(&encoded[4..4 + len]).unwrap();
        match decoded {
            crate::protocol::ClientMessage::Command(RemuxCommand::EnterNormal) => {}
            other => panic!("unexpected variant: {other:?}"),
        }
    }

    #[test]
    fn round_trip_enter_command_mode() {
        use crate::protocol::decode_message_length;
        use crate::protocol::encode_message;
        let msg = crate::protocol::ClientMessage::Command(RemuxCommand::EnterCommandMode);
        let encoded = encode_message(&msg).unwrap();
        let len = decode_message_length(encoded[..4].try_into().unwrap());
        let decoded: crate::protocol::ClientMessage =
            serde_json::from_slice(&encoded[4..4 + len]).unwrap();
        match decoded {
            crate::protocol::ClientMessage::Command(RemuxCommand::EnterCommandMode) => {}
            other => panic!("unexpected variant: {other:?}"),
        }
    }

    // -- Shortcut group entry tests -----------------------------------------

    #[test]
    fn alt_p_enters_command_mode_at_pane_group() {
        let mut handler = handler_with_alt_p_group();
        let key = KeyEvent::new_with_kind_and_state(
            KeyCode::Char('p'),
            KeyModifiers::ALT,
            KeyEventKind::Press,
            crossterm::event::KeyEventState::NONE,
        );
        let action = handler.handle_key(key);
        assert_eq!(handler.mode, Mode::Command);
        match action {
            InputAction::ShowWhichKey { label, entries, .. } => {
                assert_eq!(label, "Pane");
                let keys: Vec<&str> = entries.iter().map(|(k, _)| k.as_str()).collect();
                assert!(keys.contains(&"n"));
                assert!(keys.contains(&"h/\u{2190}"));
            }
            other => panic!("expected ShowWhichKey for Pane, got {other:?}"),
        }
    }

    #[test]
    fn alt_h_executes_command_stays_normal() {
        let mut handler = InputHandler::with_defaults();
        let key = KeyEvent::new_with_kind_and_state(
            KeyCode::Char('h'),
            KeyModifiers::ALT,
            KeyEventKind::Press,
            crossterm::event::KeyEventState::NONE,
        );
        let action = handler.handle_key(key);
        assert_eq!(handler.mode, Mode::Normal);
        assert_eq!(action, InputAction::Execute(RemuxCommand::PaneFocusLeft));
    }

    #[test]
    fn escape_from_group_shortcut_returns_to_normal() {
        let mut handler = handler_with_alt_p_group();
        // Enter command mode at Pane group via Alt-p
        let alt_p = KeyEvent::new_with_kind_and_state(
            KeyCode::Char('p'),
            KeyModifiers::ALT,
            KeyEventKind::Press,
            crossterm::event::KeyEventState::NONE,
        );
        handler.handle_key(alt_p);
        assert_eq!(handler.mode, Mode::Command);

        // Escape returns to Normal
        let esc = KeyEvent::new_with_kind_and_state(
            KeyCode::Esc,
            KeyModifiers::NONE,
            KeyEventKind::Press,
            crossterm::event::KeyEventState::NONE,
        );
        let action = handler.handle_key(esc);
        assert_eq!(handler.mode, Mode::Normal);
        assert_eq!(action, InputAction::ModeChanged(Mode::Normal));
    }

    #[test]
    fn alt_p_then_n_creates_pane() {
        let mut handler = handler_with_alt_p_group();
        // Alt-p enters Pane group
        let alt_p = KeyEvent::new_with_kind_and_state(
            KeyCode::Char('p'),
            KeyModifiers::ALT,
            KeyEventKind::Press,
            crossterm::event::KeyEventState::NONE,
        );
        handler.handle_key(alt_p);
        assert_eq!(handler.mode, Mode::Command);

        // 'n' creates a new pane (default: "PaneNew; EnterNormal")
        let n = KeyEvent::new_with_kind_and_state(
            KeyCode::Char('n'),
            KeyModifiers::NONE,
            KeyEventKind::Press,
            crossterm::event::KeyEventState::NONE,
        );
        let action = handler.handle_key(n);
        assert_eq!(action, InputAction::Execute(RemuxCommand::PaneNew));
        assert_eq!(handler.mode, Mode::Normal);
    }

    // -- Sticky group (Resize submenu) --------------------------------------

    #[test]
    fn resize_group_is_sticky_keeps_menu_open() {
        let mut handler = InputHandler::with_defaults();
        // Enter command mode and navigate Prefix > p > R (Resize).
        handler.handle_key(ctrl_key('a'));
        handler.handle_key(char_key('p'));
        let enter_resize = handler.handle_key(char_key('R'));
        match enter_resize {
            InputAction::ShowWhichKey { label, .. } => assert_eq!(label, "Resize"),
            other => panic!("expected ShowWhichKey for Resize, got {other:?}"),
        }
        assert_eq!(handler.mode, Mode::Command);

        // First 'l' resizes right AND keeps the Resize menu open.
        let first = handler.handle_key(char_key('l'));
        match first {
            InputAction::ExecuteAndShowWhichKey {
                command,
                label,
                entries,
                ..
            } => {
                assert_eq!(command, RemuxCommand::ResizeRight(5));
                assert_eq!(label, "Resize");
                let keys: Vec<&str> = entries.iter().map(|(k, _)| k.as_str()).collect();
                assert!(keys.contains(&"h/\u{2190}"));
                assert!(keys.contains(&"l/\u{2192}"));
            }
            other => panic!("expected ExecuteAndShowWhichKey, got {other:?}"),
        }
        // The state dropped back to the parent group path ['p','R'] and we're
        // still in Command mode.
        assert_eq!(handler.keybinding_state.path(), tree_path("pR"));
        assert_eq!(handler.mode, Mode::Command);

        // A second 'l' resolves to the resize leaf again (still sticky).
        let second = handler.handle_key(char_key('l'));
        match second {
            InputAction::ExecuteAndShowWhichKey { command, .. } => {
                assert_eq!(command, RemuxCommand::ResizeRight(5));
            }
            other => panic!("expected ExecuteAndShowWhichKey on second resize, got {other:?}"),
        }
        assert_eq!(handler.keybinding_state.path(), tree_path("pR"));
        assert_eq!(handler.mode, Mode::Command);
    }

    #[test]
    fn non_sticky_group_leaf_executes_and_resets() {
        // Tab > new is a non-sticky group leaf: it must still return a plain
        // command and reset the tree state to root.
        let mut handler = InputHandler::with_defaults();
        handler.handle_key(ctrl_key('a'));
        handler.handle_key(char_key('t'));
        let action = handler.handle_key(char_key('n'));
        assert_eq!(action, InputAction::Execute(RemuxCommand::TabNew));
        assert_eq!(handler.mode, Mode::Normal);
        assert!(handler.keybinding_state.is_at_root());
    }

    #[test]
    fn escape_from_sticky_resize_group_returns_to_normal() {
        let mut handler = InputHandler::with_defaults();
        handler.handle_key(ctrl_key('a'));
        handler.handle_key(char_key('p'));
        handler.handle_key(char_key('R'));
        // Perform one resize; the menu stays open at ['p','R'].
        handler.handle_key(char_key('l'));
        assert_eq!(handler.keybinding_state.path(), tree_path("pR"));

        // ESC exits the sticky menu back to Normal and resets the state.
        let action = handler.handle_key(esc_key());
        assert_eq!(action, InputAction::ModeChanged(Mode::Normal));
        assert_eq!(handler.mode, Mode::Normal);
        assert!(handler.keybinding_state.is_at_root());
    }

    // -- reload_keybindings (config hot-reload) -----------------------------

    #[test]
    fn reload_keybindings_swaps_tree_and_leader() {
        let mut handler = InputHandler::with_defaults();

        // Default tree has no 'q' binding at root, and the default leader is
        // Ctrl-a.
        assert!(handler.keybinding_tree.lookup(&tree_path("q")).is_none());
        let ctrl_a = ctrl_key('a');
        assert!(matches!(
            handler.handle_key(ctrl_a),
            InputAction::ShowWhichKey { .. }
        ));
        assert_eq!(handler.mode, Mode::Command);
        handler.mode = Mode::Normal;
        handler.keybinding_state.reset();

        // Build a distinct tree that binds 'q' at root and a new leader (Ctrl-b).
        let mut root = std::collections::HashMap::new();
        root.insert(
            TreeKey::Char('q'),
            KeyNode::Leaf {
                label: "new tab".to_string(),
                action: vec!["TabNew".to_string(), "EnterNormal".to_string()],
            },
        );
        let new_tree = KeybindingTree { root };
        let new_leader = ctrl_key('b');

        handler.reload_keybindings(
            new_tree,
            new_leader,
            ShortcutBindings::default(),
            SessionManagerBindings::default(),
        );

        // The tree actually changed: 'q' now resolves at root.
        assert!(handler.keybinding_tree.lookup(&tree_path("q")).is_some());

        // The old leader (Ctrl-a) no longer enters Command mode; it is a normal
        // keystroke forwarded to the PTY.
        let action = handler.handle_key(ctrl_key('a'));
        assert_eq!(handler.mode, Mode::Normal);
        assert!(matches!(action, InputAction::SendToPty(_)));

        // The new leader (Ctrl-b) enters Command mode.
        let action = handler.handle_key(ctrl_key('b'));
        assert_eq!(handler.mode, Mode::Command);
        assert!(matches!(action, InputAction::ShowWhichKey { .. }));
    }

    #[test]
    fn reload_keybindings_resets_in_progress_chord() {
        let mut handler = InputHandler::with_defaults();

        // Simulate an in-progress Command-mode chord.
        handler.mode = Mode::Command;
        handler.keybinding_state.push(TreeKey::Char('t'));
        assert!(!handler.keybinding_state.is_at_root());

        handler.reload_keybindings(
            KeybindingTree::default(),
            handler.leader_key,
            ShortcutBindings::default(),
            SessionManagerBindings::default(),
        );

        // The stale chord path was reset so it can't misfire on the new tree.
        assert!(handler.keybinding_state.is_at_root());
    }

    // -----------------------------------------------------------------------
    // Session switch overlay
    // -----------------------------------------------------------------------

    fn remote(name: &str) -> ConnId {
        ConnId::Remote(name.to_string())
    }

    #[test]
    fn session_switch_entries_carry_server_and_is_current() {
        let mut overlay = SessionSwitchOverlay::new();
        overlay.merge_server(
            ConnId::Local,
            vec![
                ("alpha".to_string(), true, None),
                ("beta".to_string(), false, None),
                ("api".to_string(), false, Some("work".to_string())),
            ],
        );

        assert_eq!(overlay.entries.len(), 3);
        assert_eq!(
            overlay.entries[0],
            SessionSwitchEntry {
                server: ConnId::Local,
                name: "alpha".to_string(),
                is_current: true,
                folder: None,
            }
        );
        assert_eq!(
            overlay.entries[1],
            SessionSwitchEntry {
                server: ConnId::Local,
                name: "beta".to_string(),
                is_current: false,
                folder: None,
            }
        );
        // The foldered row carries its folder through to the entry.
        assert_eq!(
            overlay.entries[2],
            SessionSwitchEntry {
                server: ConnId::Local,
                name: "api".to_string(),
                is_current: false,
                folder: Some("work".to_string()),
            }
        );
    }

    #[test]
    fn session_switch_entry_label_prefixes_folder_display_only() {
        // A foldered entry renders as `folder/name`; an unfoldered one renders
        // just the bare name. The folder is display-only.
        let foldered = SessionSwitchEntry {
            server: ConnId::Local,
            name: "api".to_string(),
            is_current: false,
            folder: Some("work".to_string()),
        };
        let unfoldered = SessionSwitchEntry {
            server: ConnId::Local,
            name: "api".to_string(),
            is_current: false,
            folder: None,
        };
        let empty_folder = SessionSwitchEntry {
            server: ConnId::Local,
            name: "api".to_string(),
            is_current: false,
            folder: Some(String::new()),
        };
        assert_eq!(SessionSwitchOverlay::entry_label(&foldered), "work/api");
        assert_eq!(SessionSwitchOverlay::entry_label(&unfoldered), "api");
        // An empty folder string is treated as no folder (no leading slash).
        assert_eq!(SessionSwitchOverlay::entry_label(&empty_folder), "api");
    }

    #[test]
    fn session_switch_render_shows_folder_prefix_confirm_returns_bare_name() {
        use crate::config::theme::Theme;

        let mut handler = InputHandler::with_defaults();
        handler.mode = Mode::Command;
        let mut overlay = SessionSwitchOverlay::new();
        overlay.merge_server(
            ConnId::Local,
            vec![
                ("api".to_string(), true, Some("work".to_string())),
                ("scratch".to_string(), false, None),
            ],
        );

        // (a) The rendered popup shows the folder-prefixed label for the
        //     foldered session and the bare name for the unfiled one.
        let theme = Theme::default();
        let commands = overlay.render(80, 24, &theme);
        assert!(
            commands.iter().any(|c| c.text.contains("work/api")),
            "foldered session should render with its folder prefix"
        );
        assert!(
            commands
                .iter()
                .any(|c| c.text.contains("scratch") && !c.text.contains('/')),
            "unfiled session should render with just its bare name"
        );

        handler.session_switch = Some(overlay);

        // (b) Selecting the foldered session and confirming returns the BARE
        //     session name, never the folder-prefixed display label.
        let action = handler.handle_session_switch_key(enter_key());
        match action {
            InputAction::SessionSwitchConfirm { server, session } => {
                assert_eq!(server, ConnId::Local);
                assert_eq!(session, "api");
            }
            other => panic!("expected SessionSwitchConfirm, got {other:?}"),
        }
    }

    #[test]
    fn session_switch_render_multibyte_label_no_panic_char_boundary() {
        use crate::config::theme::Theme;

        let mut overlay = SessionSwitchOverlay::new();
        // A remote session whose name is long and multibyte, so that even
        // without the old `server: ` prefix the SESSION ROW itself (marker +
        // name) overflows inner_width and hits the truncation branch. This
        // guards against reintroducing a byte-slice truncation that would
        // panic when the cut lands mid-UTF-8.
        overlay.merge_server(
            remote("srv"),
            vec![("日本語のセッション名前がとても長い".to_string(), true, None)],
        );

        let theme = Theme::default();
        // Narrow screen forces inner_width (= popup_width - 2 = 18) truncation
        // at a byte offset that is not a UTF-8 char boundary.
        let commands = overlay.render(20, 24, &theme);
        assert!(!commands.is_empty());

        // The truncated session row is drawn at x = start_x + 1 (start_x = 0
        // when popup_width == screen_cols) and begins with the current-session
        // marker `* ` (which the separator header never does). It must be
        // truncated on a char boundary to exactly inner_width columns.
        let inner_width = 18usize;
        let truncated = commands.iter().find(|c| {
            c.x == 1 && c.text.starts_with("* ") && c.text.chars().count() == inner_width
        });
        assert!(
            truncated.is_some(),
            "expected the session row truncated to {inner_width} chars"
        );
    }

    #[test]
    fn session_switch_render_groups_remotes_under_labeled_separator() {
        use crate::config::theme::Theme;

        let mut overlay = SessionSwitchOverlay::new();
        overlay.merge_server(
            ConnId::Local,
            vec![
                ("Session 1".to_string(), false, None),
                ("Session 2".to_string(), true, None),
            ],
        );
        overlay.merge_server(
            remote("mini"),
            vec![
                ("Session 1".to_string(), false, None),
                ("Session 2".to_string(), false, None),
            ],
        );

        let theme = Theme::default();
        // Comfortable size so nothing is clamped or truncated.
        let commands = overlay.render(80, 24, &theme);

        // (a) A separator header for the remote "mini" group is drawn: its text
        //     names the server and is filled with the box-drawing dash.
        let separator = commands
            .iter()
            .find(|c| c.text.contains("mini") && c.text.contains('\u{2500}'));
        assert!(
            separator.is_some(),
            "expected a labeled separator row for the remote group"
        );

        // (b) No session row carries the old `mini: ` prefix. (The separator
        //     legitimately contains "mini", so match the colon-suffixed form.)
        assert!(
            commands.iter().all(|c| !c.text.contains("mini:")),
            "no row should carry the old `mini: ` prefix"
        );
    }

    #[test]
    fn session_switch_render_local_only_has_no_separator() {
        use crate::config::theme::Theme;

        let mut overlay = SessionSwitchOverlay::new();
        overlay.merge_server(
            ConnId::Local,
            vec![
                ("Session 1".to_string(), true, None),
                ("Session 2".to_string(), false, None),
            ],
        );

        let theme = Theme::default();
        let commands = overlay.render(80, 24, &theme);

        // No group-separator header should appear for a Local-only list: the
        // only rows starting with the box-drawing dash are the top and bottom
        // borders (which begin with the rounded corners, not a bare dash).
        let mid_dash_rows = commands
            .iter()
            .filter(|c| c.x == 1 && c.text.starts_with('\u{2500}'))
            .count();
        assert_eq!(mid_dash_rows, 0, "Local-only list must render no separator");
    }

    #[test]
    fn session_switch_popup_height_accounts_for_separator() {
        use crate::config::theme::Theme;
        use std::collections::BTreeSet;

        let mut overlay = SessionSwitchOverlay::new();
        overlay.merge_server(
            ConnId::Local,
            vec![
                ("l1".to_string(), false, None),
                ("l2".to_string(), true, None),
            ],
        );
        overlay.merge_server(
            remote("mini"),
            vec![
                ("r1".to_string(), false, None),
                ("r2".to_string(), false, None),
            ],
        );

        let theme = Theme::default();
        // Screen tall enough that the popup is not clamped.
        let commands = overlay.render(80, 24, &theme);

        // Distinct screen rows drawn == popup height == 2 borders + 4 sessions
        // + 1 separator = 7.
        let rows: BTreeSet<u16> = commands.iter().map(|c| c.y).collect();
        assert_eq!(rows.len(), 7, "height must include the separator row");
    }

    #[test]
    fn session_switch_orders_local_first_then_remotes_by_name() {
        let mut overlay = SessionSwitchOverlay::new();
        // Merge out of order: a remote first, then local, then another remote.
        overlay.merge_server(remote("zulu"), vec![("z1".to_string(), false, None)]);
        overlay.merge_server(ConnId::Local, vec![("l1".to_string(), true, None)]);
        overlay.merge_server(remote("alpha"), vec![("a1".to_string(), true, None)]);

        let servers: Vec<&ConnId> = overlay.entries.iter().map(|e| &e.server).collect();
        assert_eq!(
            servers,
            vec![&ConnId::Local, &remote("alpha"), &remote("zulu")]
        );
    }

    #[test]
    fn session_switch_within_server_keeps_tree_order() {
        let mut overlay = SessionSwitchOverlay::new();
        overlay.merge_server(
            remote("mini"),
            vec![
                ("build".to_string(), false, None),
                ("test".to_string(), true, None),
                ("deploy".to_string(), false, None),
            ],
        );
        let names: Vec<&str> = overlay.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["build", "test", "deploy"]);
    }

    #[test]
    fn session_switch_re_merge_replaces_not_duplicates() {
        let mut overlay = SessionSwitchOverlay::new();
        overlay.merge_server(
            ConnId::Local,
            vec![
                ("a".to_string(), true, None),
                ("b".to_string(), false, None),
            ],
        );
        overlay.merge_server(remote("mini"), vec![("x".to_string(), true, None)]);
        assert_eq!(overlay.entries.len(), 3);

        // A re-received tree for Local with a changed list replaces the two
        // prior Local rows rather than appending.
        overlay.merge_server(ConnId::Local, vec![("c".to_string(), false, None)]);
        assert_eq!(overlay.entries.len(), 2);
        let local: Vec<&str> = overlay
            .entries
            .iter()
            .filter(|e| e.server == ConnId::Local)
            .map(|e| e.name.as_str())
            .collect();
        assert_eq!(local, vec!["c"]);
    }

    #[test]
    fn session_switch_confirm_returns_selected_server_and_session() {
        let mut handler = InputHandler::with_defaults();
        handler.mode = Mode::Command;
        let mut overlay = SessionSwitchOverlay::new();
        overlay.merge_server(ConnId::Local, vec![("local-sess".to_string(), true, None)]);
        overlay.merge_server(
            remote("mini"),
            vec![("remote-sess".to_string(), false, None)],
        );
        handler.session_switch = Some(overlay);

        // Move down to the second (remote) entry, then confirm.
        let _ = handler.handle_session_switch_key(char_key('j'));
        let action = handler.handle_session_switch_key(enter_key());
        match action {
            InputAction::SessionSwitchConfirm { server, session } => {
                assert_eq!(server, remote("mini"));
                assert_eq!(session, "remote-sess");
            }
            other => panic!("expected SessionSwitchConfirm, got {other:?}"),
        }
        // Overlay closed and mode restored.
        assert!(handler.session_switch.is_none());
        assert_eq!(handler.mode, Mode::Normal);
    }

    #[test]
    fn session_manager_create_session_on_remote_carries_remote_server() {
        use crate::client::registry::RemoteState;
        use crate::client::session_manager::{NodeType, SessionManagerAction, SessionManagerState};

        let mut handler = InputHandler::with_defaults();
        handler.mode = Mode::SessionManager;

        let mut sm = SessionManagerState::new();
        sm.set_roster(vec![
            (
                ConnId::Local,
                "local".to_string(),
                RemoteState::Connected,
                None,
            ),
            (
                remote("mini"),
                "mini".to_string(),
                RemoteState::Connected,
                None,
            ),
        ]);
        // Select the connected remote server node.
        let idx = sm
            .model
            .rows
            .iter()
            .position(
                |r| matches!(&r.node_type, NodeType::Server { id, .. } if *id == remote("mini")),
            )
            .unwrap();
        sm.model.selected = idx;
        // The overlay opens with the search bar focused; this test drives the
        // tree, so hand focus over first (as Tab/Down/Enter would).
        sm.focus_tree();
        handler.session_manager = Some(sm);

        // 'n' starts create-session; type a name; Enter -> folder select; Enter
        // accepts "(none)" and emits the completed action.
        let _ = handler.handle_session_manager_key(char_key('n'));
        let _ = handler.handle_session_manager_key(char_key('s'));
        let _ = handler.handle_session_manager_key(char_key('1'));
        let _ = handler.handle_session_manager_key(enter_key());
        let action = handler.handle_session_manager_key(enter_key());
        match action {
            InputAction::SessionManagerAction(SessionManagerAction::CreateSession {
                server,
                name,
                folder,
            }) => {
                assert_eq!(server, remote("mini"));
                assert_eq!(name, "s1");
                assert_eq!(folder, None);
            }
            other => panic!("expected CreateSession on remote, got {other:?}"),
        }
    }

    #[test]
    fn session_manager_tab_rename_chord_on_remote_carries_remote() {
        use crate::client::registry::RemoteState;
        use crate::client::session_manager::{
            NodeType, RenameKind, SessionManagerAction, SessionManagerState,
        };
        use crate::protocol::{FolderTreeEntry, PaneTreeEntry, SessionTreeEntry, TabTreeEntry};

        let mut handler = InputHandler::with_defaults();
        handler.mode = Mode::SessionManager;

        let mut sm = SessionManagerState::new();
        sm.set_roster(vec![
            (
                ConnId::Local,
                "local".to_string(),
                RemoteState::Connected,
                None,
            ),
            (remote("pi"), "pi".to_string(), RemoteState::Connected, None),
        ]);
        let folders = vec![FolderTreeEntry {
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
                client_count: 0,
                is_current: false,
            }],
        }];
        sm.update_tree(remote("pi"), folders, Vec::new(), Vec::new());
        // Expand the remote server node so its session/tab rows appear.
        let sidx = sm
            .model
            .rows
            .iter()
            .position(
                |r| matches!(&r.node_type, NodeType::Server { id, .. } if *id == remote("pi")),
            )
            .unwrap();
        sm.model.selected = sidx;
        sm.expand_selected();
        // Select the remote tab row.
        let tidx = sm
            .model
            .rows
            .iter()
            .position(
                |r| matches!(&r.node_type, NodeType::Tab { server, .. } if *server == remote("pi")),
            )
            .unwrap();
        sm.model.selected = tidx;
        sm.focus_tree();
        handler.session_manager = Some(sm);

        // Chord t,r -> rename sub-mode; type "x"; Enter confirms and emits the
        // Rename action carrying the remote server + Tab target.
        let _ = handler.handle_session_manager_key(char_key('t'));
        let _ = handler.handle_session_manager_key(char_key('r'));
        let _ = handler.handle_session_manager_key(char_key('x'));
        let action = handler.handle_session_manager_key(enter_key());
        match action {
            InputAction::SessionManagerAction(SessionManagerAction::Rename {
                server,
                kind,
                new_name,
            }) => {
                assert_eq!(server, remote("pi"));
                assert!(
                    matches!(kind, RenameKind::Tab { ref session, tab_index: 0 } if session == "proj")
                );
                assert_eq!(new_name, "x");
            }
            other => panic!("expected Rename on remote, got {other:?}"),
        }
    }

    /// Build a session-manager handler over a one-folder/one-session/one-tab
    /// local tree, for the search-bar routing tests.
    fn search_handler() -> InputHandler {
        use crate::client::registry::RemoteState;
        use crate::client::session_manager::SessionManagerState;
        use crate::protocol::{FolderTreeEntry, PaneTreeEntry, SessionTreeEntry, TabTreeEntry};

        let mut handler = InputHandler::with_defaults();
        handler.mode = Mode::SessionManager;
        let mut sm = SessionManagerState::new();
        sm.set_roster(vec![(
            ConnId::Local,
            "local".to_string(),
            RemoteState::Connected,
            None,
        )]);
        sm.update_tree(
            ConnId::Local,
            vec![FolderTreeEntry {
                name: "work".to_string(),
                sessions: vec![SessionTreeEntry {
                    name: "alpha".to_string(),
                    tabs: vec![TabTreeEntry {
                        is_active: true,
                        id: 1,
                        name: "editor".to_string(),
                        panes: vec![PaneTreeEntry {
                            cwd: None,
                            id: 10,
                            name: "zsh".to_string(),
                            is_focused: true,
                        }],
                    }],
                    client_count: 0,
                    is_current: false,
                }],
            }],
            Vec::new(),
            Vec::new(),
        );
        handler.session_manager = Some(sm);
        handler
    }

    /// Open the overlay on a one-view local tree through the production
    /// constructor, as every open does.
    fn open_views_manager(handler: &mut InputHandler) {
        use crate::client::registry::RemoteState;

        handler.mode = Mode::SessionManager;
        let mut sm = handler.new_session_manager();
        sm.set_roster(vec![(
            ConnId::Local,
            "local".to_string(),
            RemoteState::Connected,
            None,
        )]);
        sm.set_views(vec![(7, "dev".to_string(), vec![(1, ConnId::Local, 10)])]);
        handler.session_manager = Some(sm);
    }

    fn press(handler: &mut InputHandler, keys: &str) {
        for c in keys.chars() {
            let _ = handler.handle_key(char_key(c));
        }
    }

    fn close_manager(handler: &mut InputHandler) {
        for _ in 0..3 {
            if handler.session_manager.is_none() {
                return;
            }
            let _ = handler.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        }
        assert!(handler.session_manager.is_none(), "Esc did not close it");
    }

    fn manager_rows(handler: &InputHandler) -> Vec<String> {
        let sm = handler.session_manager.as_ref().unwrap();
        sm.model
            .rows
            .iter()
            .map(|r| r.display_name.clone())
            .collect()
    }

    #[test]
    fn views_expansion_survives_closing_and_reopening_the_manager() {
        let mut handler = InputHandler::with_defaults();
        open_views_manager(&mut handler);
        assert_eq!(manager_rows(&handler), ["local", "Views"]);
        press(&mut handler, "jljl");
        close_manager(&mut handler);

        open_views_manager(&mut handler);
        assert_eq!(manager_rows(&handler), ["local", "Views", "dev", "pane-10"]);
    }

    #[test]
    fn a_views_collapse_survives_closing_and_reopening_the_manager() {
        let mut handler = InputHandler::with_defaults();
        open_views_manager(&mut handler);
        press(&mut handler, "jljl");
        close_manager(&mut handler);

        open_views_manager(&mut handler);
        press(&mut handler, "jjh");
        close_manager(&mut handler);
        open_views_manager(&mut handler);
        assert_eq!(manager_rows(&handler), ["local", "Views", "dev"]);

        press(&mut handler, "jh");
        close_manager(&mut handler);
        open_views_manager(&mut handler);
        assert_eq!(manager_rows(&handler), ["local", "Views"]);
    }

    #[test]
    fn a_search_does_not_change_what_the_next_open_shows() {
        let mut handler = InputHandler::with_defaults();
        open_views_manager(&mut handler);
        press(&mut handler, "/pane");
        assert!(manager_rows(&handler).contains(&"pane-10".to_string()));
        close_manager(&mut handler);

        open_views_manager(&mut handler);
        assert_eq!(manager_rows(&handler), ["local", "Views"]);
    }

    /// `search_handler()` with the search bar focused -- reached the way a user
    /// reaches it, by pressing `/` on the tree the overlay now opens on.
    fn search_focused_handler() -> InputHandler {
        let mut handler = search_handler();
        assert!(
            !handler.session_manager.as_ref().unwrap().search_focused,
            "the overlay must open on the tree"
        );
        let _ = handler.handle_session_manager_key(char_key('/'));
        assert!(
            handler.session_manager.as_ref().unwrap().search_focused,
            "`/` must focus the search bar"
        );
        handler
    }

    #[test]
    fn a_keystroke_freezes_the_selection_against_a_later_tree_push() {
        use crate::client::registry::RemoteState;
        use crate::protocol::{FolderTreeEntry, PaneTreeEntry, SessionTreeEntry, TabTreeEntry};

        // The fixture's tree carries no current session, so the one snap is
        // still unspent when the user starts navigating. Pressing `j` must
        // spend it: a current session arriving afterwards (the tree is
        // re-pushed on any structural change anywhere) must not move a cursor
        // the user is driving.
        let mut handler = search_handler();
        let _ = handler.handle_session_manager_key(char_key('j'));
        let moved = handler.session_manager.as_ref().unwrap().model.selected;
        // Named, not just non-zero: the `work` folder row is a different NODE
        // from the current session pushed below, so an index that survives by
        // coincidence cannot pass this.
        let node_under_cursor = |h: &InputHandler| {
            h.session_manager
                .as_ref()
                .unwrap()
                .model
                .rows
                .get(moved)
                .map(|r| r.display_name.clone())
        };
        assert_eq!(node_under_cursor(&handler).as_deref(), Some("work"));

        let sm = handler.session_manager.as_mut().unwrap();
        sm.set_roster(vec![(
            ConnId::Local,
            "local".to_string(),
            RemoteState::Connected,
            None,
        )]);
        sm.update_tree(
            ConnId::Local,
            vec![FolderTreeEntry {
                name: "work".to_string(),
                sessions: Vec::new(),
            }],
            vec![SessionTreeEntry {
                name: "later".to_string(),
                tabs: vec![TabTreeEntry {
                    is_active: true,
                    id: 1,
                    name: "editor".to_string(),
                    panes: vec![PaneTreeEntry {
                        cwd: None,
                        id: 10,
                        name: "zsh".to_string(),
                        is_focused: true,
                    }],
                }],
                client_count: 0,
                is_current: true,
            }],
            Vec::new(),
        );
        let sm = handler.session_manager.as_ref().unwrap();
        assert_eq!(
            sm.model.selected, moved,
            "a later push yanked the cursor back to the current session"
        );
        assert_eq!(
            sm.model
                .rows
                .get(sm.model.selected)
                .map(|r| &r.display_name),
            Some(&"work".to_string()),
            "the cursor is no longer on the node the user left it on"
        );
    }

    #[test]
    fn session_manager_opens_on_the_tree_so_command_keys_are_commands() {
        // The other half of `session_manager_search_bar_swallows_command_keys`:
        // with focus on the tree, the same keys are the commands they name.
        let mut handler = search_handler();
        // Down onto the folder row, then `d`: the delete confirm, not a query.
        let _ = handler.handle_session_manager_key(make_key(KeyCode::Down, KeyModifiers::NONE));
        let _ = handler.handle_session_manager_key(char_key('d'));
        let sm = handler.session_manager.as_ref().unwrap();
        assert!(
            matches!(
                &sm.sub_mode,
                crate::client::session_manager::SubMode::ConfirmDelete { .. }
            ),
            "expected the delete confirm, got {:?}",
            sm.sub_mode
        );
        assert!(
            sm.model.query.is_empty(),
            "`d` was typed into the query instead of firing the command"
        );
    }

    #[test]
    fn session_manager_search_bar_swallows_command_keys() {
        let mut handler = search_focused_handler();
        // With the search bar focused, `q` is text -- not the close key -- and
        // `d` does not open the delete prompt.
        for c in "qd".chars() {
            let a = handler.handle_session_manager_key(char_key(c));
            assert!(matches!(a, InputAction::SessionManagerUpdate));
        }
        let sm = handler.session_manager.as_ref().unwrap();
        assert_eq!(sm.model.query, "qd");
        assert!(matches!(
            sm.sub_mode,
            crate::client::session_manager::SubMode::Navigate
        ));

        // Ctrl-U clears; Backspace pops.
        let _ = handler.handle_session_manager_key(ctrl_key('u'));
        assert_eq!(handler.session_manager.as_ref().unwrap().model.query, "");
        let _ = handler.handle_session_manager_key(char_key('a'));
        let _ = handler.handle_session_manager_key(char_key('b'));
        let _ =
            handler.handle_session_manager_key(make_key(KeyCode::Backspace, KeyModifiers::NONE));
        assert_eq!(handler.session_manager.as_ref().unwrap().model.query, "a");
    }

    #[test]
    fn session_manager_tab_hands_focus_to_the_tree() {
        let mut handler = search_focused_handler();
        let _ = handler.handle_session_manager_key(make_key(KeyCode::Tab, KeyModifiers::NONE));
        let sm = handler.session_manager.as_ref().unwrap();
        assert!(!sm.search_focused);
        // Focus moved without also moving the selection.
        assert_eq!(sm.model.selected, 0);

        // `j` now navigates instead of typing.
        let _ = handler.handle_session_manager_key(char_key('j'));
        let sm = handler.session_manager.as_ref().unwrap();
        assert_eq!(sm.model.selected, 1);
        assert!(sm.model.query.is_empty());
    }

    #[test]
    fn session_manager_query_survives_the_delete_sub_mode() {
        use crate::client::session_manager::SubMode;

        let mut handler = search_focused_handler();
        // Filter to the session, then take tree focus and delete it: the query
        // must still be there while the confirm prompt is up (this is what
        // modelling search as a SubMode would have broken).
        for c in "alpha".chars() {
            let _ = handler.handle_session_manager_key(char_key(c));
        }
        // Down only hands focus to the tree; the query already placed the
        // selection on `alpha` itself (the direct hit), not on its folder.
        let _ = handler.handle_session_manager_key(make_key(KeyCode::Down, KeyModifiers::NONE));
        let _ = handler.handle_session_manager_key(char_key('d'));
        let sm = handler.session_manager.as_ref().unwrap();
        // Named exactly: `contains("alpha")` also passes for "tab 0 in 'alpha'",
        // which is what the old two-`j` navigation was actually landing on.
        assert!(
            matches!(&sm.sub_mode, SubMode::ConfirmDelete { description: d, .. } if d == "session 'alpha'"),
            "expected the delete confirm for the filtered session, got {:?}",
            sm.sub_mode
        );
        assert_eq!(
            sm.model.query, "alpha",
            "the query must survive the sub-mode"
        );
    }

    #[test]
    fn session_manager_slash_refocuses_the_search_bar() {
        // The overlay opens on the tree, so this starts where a user starts.
        let mut handler = search_handler();
        // Half-type a chord, then `/`: focus moves and the prefix is dropped so
        // it cannot complete later.
        let _ = handler.handle_session_manager_key(char_key('t'));
        assert_eq!(
            handler.session_manager.as_ref().unwrap().pending_chord(),
            Some('t')
        );
        let a = handler.handle_session_manager_key(char_key('/'));
        assert!(matches!(a, InputAction::SessionManagerUpdate));
        let sm = handler.session_manager.as_ref().unwrap();
        assert!(sm.search_focused);
        assert_eq!(sm.pending_chord(), None);
        assert!(
            sm.model.query.is_empty(),
            "`/` must not type itself into the query"
        );
    }

    #[test]
    fn session_manager_esc_from_the_search_bar_closes() {
        let mut handler = search_focused_handler();
        let _ = handler.handle_session_manager_key(char_key('a'));
        let a = handler.handle_session_manager_key(esc_key());
        assert!(matches!(a, InputAction::SessionManagerClose));
        assert!(handler.session_manager.is_none());
        assert_eq!(handler.mode, Mode::Normal);
    }

    #[test]
    fn session_manager_chord_prefix_then_esc_cancels() {
        use crate::client::registry::RemoteState;
        use crate::client::session_manager::SessionManagerState;

        let mut handler = InputHandler::with_defaults();
        handler.mode = Mode::SessionManager;
        let mut sm = SessionManagerState::new();
        sm.set_roster(vec![(
            ConnId::Local,
            "local".to_string(),
            RemoteState::Connected,
            None,
        )]);
        sm.focus_tree();
        handler.session_manager = Some(sm);

        // 't' starts a pending chord; Esc cancels it WITHOUT closing the overlay.
        let a1 = handler.handle_session_manager_key(char_key('t'));
        assert!(matches!(a1, InputAction::SessionManagerUpdate));
        assert_eq!(
            handler.session_manager.as_ref().unwrap().pending_chord(),
            Some('t')
        );
        let a2 = handler.handle_session_manager_key(esc_key());
        assert!(matches!(a2, InputAction::SessionManagerUpdate));
        assert!(handler.session_manager.is_some());
        assert_eq!(
            handler.session_manager.as_ref().unwrap().pending_chord(),
            None
        );
    }

    #[test]
    fn session_switch_confirm_can_return_current_session() {
        // Selecting the currently-attached session yields a confirm for it;
        // the main loop treats a same-server re-attach as a no-op.
        let mut handler = InputHandler::with_defaults();
        handler.mode = Mode::Command;
        let mut overlay = SessionSwitchOverlay::new();
        overlay.merge_server(ConnId::Local, vec![("cur".to_string(), true, None)]);
        handler.session_switch = Some(overlay);

        let action = handler.handle_session_switch_key(enter_key());
        match action {
            InputAction::SessionSwitchConfirm { server, session } => {
                assert_eq!(server, ConnId::Local);
                assert_eq!(session, "cur");
            }
            other => panic!("expected SessionSwitchConfirm, got {other:?}"),
        }
    }

    #[test]
    fn session_switch_preselects_current_on_first_merge() {
        // The current session is deliberately NOT first, so a `selected` of its
        // index proves the preselect is real (not coincidentally 0).
        let mut overlay = SessionSwitchOverlay::new();
        overlay.merge_server(
            ConnId::Local,
            vec![
                ("first".to_string(), false, None),
                ("cur".to_string(), true, None),
                ("third".to_string(), false, None),
            ],
        );
        assert_eq!(overlay.selected, 1);
        assert_eq!(overlay.entries[overlay.selected].name, "cur");
        assert!(overlay.selection_initialized);
    }

    #[test]
    fn session_switch_does_not_resnap_after_user_moves() {
        let mut handler = InputHandler::with_defaults();
        handler.mode = Mode::Command;
        let mut overlay = SessionSwitchOverlay::new();
        // Current session preselected at index 1.
        overlay.merge_server(
            ConnId::Local,
            vec![
                ("a".to_string(), false, None),
                ("cur".to_string(), true, None),
                ("c".to_string(), false, None),
            ],
        );
        handler.session_switch = Some(overlay);

        // User moves down to index 2.
        let _ = handler.handle_session_switch_key(char_key('j'));
        assert_eq!(handler.session_switch.as_ref().unwrap().selected, 2);

        // A second async merge arrives (rebuild re-runs). It must NOT yank the
        // highlight back to the current entry.
        handler.merge_session_switch(remote("mini"), vec![("x".to_string(), true, None)]);
        assert_eq!(handler.session_switch.as_ref().unwrap().selected, 2);
    }

    #[test]
    fn session_switch_selection_follows_its_entry_when_the_list_shifts() {
        // `rebuild` runs on every `SessionTree` -- which is now also an
        // unsolicited push, because the sidebar's session-tree panel subscribes
        // to it. Local is prepended ahead of the remotes, so a later Local merge
        // shifts every remote entry down; an index-preserved highlight would
        // silently retarget.
        let mut handler = InputHandler::with_defaults();
        handler.mode = Mode::Command;
        let mut overlay = SessionSwitchOverlay::new();
        overlay.merge_server(
            remote("mini"),
            vec![
                ("x".to_string(), false, None),
                ("y".to_string(), false, None),
            ],
        );
        handler.session_switch = Some(overlay);

        // The user lands on the remote's second entry (moving also locks the
        // preselect, so the snap cannot explain the result).
        let _ = handler.handle_session_switch_key(char_key('j'));
        let ss = handler.session_switch.as_ref().unwrap();
        assert_eq!(ss.entries[ss.selected].name, "y");
        assert!(ss.selection_initialized);

        // A push for LOCAL arrives and prepends two entries.
        handler.merge_session_switch(
            ConnId::Local,
            vec![
                ("a".to_string(), false, None),
                ("b".to_string(), false, None),
            ],
        );
        let ss = handler.session_switch.as_ref().unwrap();
        assert_eq!(ss.selected, 3, "the list must actually have shifted");
        assert_eq!(ss.entries[ss.selected].name, "y");
        assert_eq!(ss.entries[ss.selected].server, remote("mini"));
    }

    #[test]
    fn folder_select_keeps_its_highlight_across_a_refresh() {
        // Same reason: this rebuilds on every `SessionTree`, so a structural
        // change made by anyone would otherwise yank the highlight to the top.
        let mut handler = InputHandler::with_defaults();
        handler.update_folder_list(
            vec!["work".to_string(), "play".to_string()],
            None,
            "sess".to_string(),
        );
        let fs = handler.folder_select.as_mut().unwrap();
        fs.selected = 1;
        let want = fs.folders[1].clone();

        handler.update_folder_list(
            vec!["work".to_string(), "play".to_string()],
            None,
            "sess".to_string(),
        );
        let fs = handler.folder_select.as_ref().unwrap();
        assert_eq!(fs.folders[fs.selected], want);
    }

    #[test]
    fn folder_select_falls_back_to_the_top_when_its_folder_is_gone() {
        let mut handler = InputHandler::with_defaults();
        handler.update_folder_list(
            vec!["work".to_string(), "play".to_string()],
            None,
            "sess".to_string(),
        );
        handler.folder_select.as_mut().unwrap().selected = 1;
        handler.update_folder_list(vec!["work".to_string()], None, "sess".to_string());
        let fs = handler.folder_select.as_ref().unwrap();
        assert_eq!(fs.selected, 0);
        assert!(fs.selected < fs.folders.len());
    }

    #[test]
    fn session_switch_no_current_defers_initialization() {
        let mut overlay = SessionSwitchOverlay::new();
        // A remote tree with no current session arrives first.
        overlay.merge_server(
            remote("mini"),
            vec![
                ("x".to_string(), false, None),
                ("y".to_string(), false, None),
            ],
        );
        assert!(!overlay.selection_initialized);
        assert_eq!(overlay.selected, 0);

        // A later tree carrying the current session then snaps to it.
        overlay.merge_server(
            ConnId::Local,
            vec![
                ("first".to_string(), false, None),
                ("cur".to_string(), true, None),
            ],
        );
        assert!(overlay.selection_initialized);
        let sel = &overlay.entries[overlay.selected];
        assert_eq!(sel.name, "cur");
        assert!(sel.is_current);
    }

    // -- Views folded into the switcher --------------------------------------

    #[test]
    fn session_switch_render_shows_views_header_and_names() {
        use crate::config::theme::Theme;
        let mut overlay = SessionSwitchOverlay::new();
        overlay.set_views(vec!["Alpha".to_string(), "Beta".to_string()]);
        // Views-only (no session entries yet, as at open before trees arrive).
        let theme = Theme::default();
        let cmds = overlay.render(80, 24, &theme);
        let text: String = cmds.iter().map(|c| c.text.as_str()).collect();
        assert!(text.contains("Views"), "missing Views header: {text:?}");
        assert!(text.contains("Alpha"), "missing view Alpha");
        assert!(text.contains("Beta"), "missing view Beta");
    }

    #[test]
    fn session_switch_snap_offset_past_views() {
        // Snap to the current session must offset by the leading view rows:
        // combined index = views.len() + entry_index.
        let mut overlay = SessionSwitchOverlay::new();
        overlay.set_views(vec!["V1".to_string(), "V2".to_string()]);
        overlay.merge_server(
            ConnId::Local,
            vec![
                ("first".to_string(), false, None),
                ("cur".to_string(), true, None),
            ],
        );
        // Current session is entry index 1; with 2 views ahead, combined = 3.
        assert_eq!(overlay.selected, 3);
        assert!(overlay.selection_initialized);
    }

    #[test]
    fn session_switch_nav_wraps_over_views_only() {
        // With views but no entries, j/k must still wrap over the views.
        let mut handler = InputHandler::with_defaults();
        handler.mode = Mode::Command;
        let mut overlay = SessionSwitchOverlay::new();
        overlay.set_views(vec!["V1".to_string(), "V2".to_string()]);
        handler.session_switch = Some(overlay);

        assert_eq!(handler.session_switch.as_ref().unwrap().selected, 0);
        let _ = handler.handle_session_switch_key(char_key('j'));
        assert_eq!(handler.session_switch.as_ref().unwrap().selected, 1);
        let _ = handler.handle_session_switch_key(char_key('j'));
        assert_eq!(handler.session_switch.as_ref().unwrap().selected, 0);
        let _ = handler.handle_session_switch_key(char_key('k'));
        assert_eq!(handler.session_switch.as_ref().unwrap().selected, 1);
    }

    #[test]
    fn session_switch_enter_on_view_returns_view_activate() {
        let mut handler = InputHandler::with_defaults();
        handler.mode = Mode::Command;
        let mut overlay = SessionSwitchOverlay::new();
        overlay.set_views(vec!["V1".to_string(), "V2".to_string()]);
        overlay.merge_server(ConnId::Local, vec![("s".to_string(), false, None)]);
        overlay.selected = 1; // second view
        handler.session_switch = Some(overlay);

        let action = handler.handle_session_switch_key(enter_key());
        match action {
            InputAction::ViewActivate { index } => assert_eq!(index, 1),
            other => panic!("expected ViewActivate, got {other:?}"),
        }
        // Overlay closed and mode reset.
        assert!(handler.session_switch.is_none());
        assert_eq!(handler.mode, Mode::Normal);
    }

    #[test]
    fn session_switch_enter_at_boundary_returns_session_confirm() {
        // The index just past the last view lands on the first session entry.
        let mut handler = InputHandler::with_defaults();
        handler.mode = Mode::Command;
        let mut overlay = SessionSwitchOverlay::new();
        overlay.set_views(vec!["V1".to_string(), "V2".to_string()]);
        overlay.merge_server(ConnId::Local, vec![("sess".to_string(), false, None)]);
        overlay.selected = 2; // == views.len(); first session entry
        handler.session_switch = Some(overlay);

        let action = handler.handle_session_switch_key(enter_key());
        match action {
            InputAction::SessionSwitchConfirm { server, session } => {
                assert_eq!(server, ConnId::Local);
                assert_eq!(session, "sess");
            }
            other => panic!("expected SessionSwitchConfirm, got {other:?}"),
        }
    }

    #[test]
    fn session_switch_views_only_enter_activates_not_close() {
        // Views present but zero sessions: Enter on a view still activates it
        // (total != 0), it does not fall through to a close.
        let mut handler = InputHandler::with_defaults();
        handler.mode = Mode::Command;
        let mut overlay = SessionSwitchOverlay::new();
        overlay.set_views(vec!["Only".to_string()]);
        handler.session_switch = Some(overlay);

        let action = handler.handle_session_switch_key(enter_key());
        assert!(matches!(action, InputAction::ViewActivate { index: 0 }));
    }

    // -- Client actions from every path ----------------------------------------

    /// A client-only action reached through an Alt shortcut opens its overlay,
    /// exactly as the same action does from a keybinding leaf. This used to be
    /// a bare `actions[0] == "SessionQuickSwitch"` literal alongside eight
    /// others that only the which-key tree could reach.
    #[test]
    fn shortcut_client_action_opens_its_overlay() {
        let mut handler = InputHandler::with_defaults();
        // Alt-s is the shipped SessionQuickSwitch shortcut.
        let action = handler.handle_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::ALT));
        assert_eq!(action, InputAction::SessionSwitchOpen);
        assert!(handler.session_switch.is_some());
    }

    /// A client action ENDS the chain it appears in -- the same rule the
    /// which-key path has always followed. Pinned because a shortcut chain
    /// used to only recognise a client action as its single element.
    #[test]
    fn client_action_ends_the_chain_it_appears_in() {
        let toml_str = r#"
            "Alt-x" = "PaneNew; ViewLayoutNext; PaneClose"
        "#;
        let value: toml::Value = toml_str.parse().unwrap();
        let mut shortcuts = ShortcutBindings::default();
        shortcuts.merge(&ShortcutBindings::from_toml(&value).unwrap());

        let mut handler = InputHandler::with_defaults();
        handler.reload_keybindings(
            KeybindingTree::default(),
            handler.leader_key,
            shortcuts,
            SessionManagerBindings::default(),
        );
        let action = handler.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::ALT));
        // The client action wins and nothing after it runs -- and neither does
        // the PaneNew before it, which is why chaining past one is a mistake.
        assert_eq!(action, InputAction::ViewLayoutNext);
    }

    /// Confirming a palette entry runs the SAME action chain a keybinding
    /// does, so the client-only actions work from the palette too.
    #[test]
    fn palette_enter_performs_a_client_action() {
        let mut handler = InputHandler::with_defaults();
        handler.mode = Mode::CommandPalette;
        handler.command_palette = Some(CommandPaletteState::new());
        for c in "ViewNew".chars() {
            handler.handle_key(char_key(c));
        }
        let action = handler.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(action, InputAction::ActivateRenameOverlay);
        assert!(handler.command_palette.is_none());
        assert!(matches!(
            handler.rename_overlay,
            Some(RenameOverlay {
                target: RenameTarget::NewView,
                ..
            })
        ));
    }

    /// The palette can also reach the mode transitions it lists -- picking
    /// `EnterSearchMode` (which was missing from the listing entirely) enters
    /// Search mode rather than shipping a no-op command to the server.
    #[test]
    fn palette_enter_performs_enter_search_mode() {
        let mut handler = InputHandler::with_defaults();
        handler.mode = Mode::CommandPalette;
        handler.command_palette = Some(CommandPaletteState::new());
        for c in "EnterSearchMode".chars() {
            handler.handle_key(char_key(c));
        }
        let action = handler.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(action, InputAction::ModeChanged(Mode::Search));
        assert_eq!(handler.mode, Mode::Search);
        assert!(handler.command_palette.is_none());
    }

    // -- Agent switcher -------------------------------------------------------

    fn agent(
        pane_id: crate::server::layout::PaneId,
        session: &str,
        state: crate::protocol::AgentState,
    ) -> crate::protocol::AgentEntry {
        crate::protocol::AgentEntry {
            pane_id,
            session: session.to_string(),
            tab_index: 0,
            command: "claude".to_string(),
            state,
            title: None,
            custom_name: None,
            cwd: None,
            name: None,
            unread: 0,
            focused: false,
        }
    }

    /// Local `a`/`b`, then a remote `far` with a pane 1 of its own: two
    /// machines sharing a pane id is the case identity exists for.
    fn agent_switch_handler() -> InputHandler {
        use crate::protocol::AgentState;
        let mut roster = crate::client::sidebar::agents::AgentRoster::new();
        roster.apply(
            &ConnId::Local,
            &[
                agent(1, "a", AgentState::Idle),
                agent(2, "b", AgentState::NeedsInput),
            ],
            true,
        );
        roster.apply(&remote("pi"), &[agent(1, "far", AgentState::Working)], true);
        let mut handler = InputHandler::with_defaults();
        handler.mode = Mode::Command;
        handler.agent_switch = Some(AgentSwitchOverlay::new(
            roster,
            true,
            crate::config::theme::CompositorTheme::default(),
        ));
        handler
    }

    fn agent_rows(commands: &[crate::client::whichkey::DrawCommand]) -> Vec<String> {
        commands
            .iter()
            .filter(|c| c.text.contains("claude") || c.text.contains("no agents"))
            .map(|c| c.text.trim_end().to_string())
            .collect()
    }

    #[test]
    fn alt_a_opens_the_agent_switcher() {
        let mut handler = InputHandler::with_defaults();
        let action = handler.handle_key(make_key(KeyCode::Char('a'), KeyModifiers::ALT));
        assert_eq!(action, InputAction::AgentSwitchOpen);
        assert_eq!(handler.mode, Mode::Command);
    }

    #[test]
    fn alt_g_opens_the_layout_switcher() {
        let mut handler = InputHandler::with_defaults();
        let action = handler.handle_key(make_key(KeyCode::Char('g'), KeyModifiers::ALT));
        assert_eq!(action, InputAction::LayoutSwitchOpen);
        assert_eq!(handler.mode, Mode::Command);
    }

    /// Open the switcher for `target` and return the request id it sent.
    fn open_layout_switch(handler: &mut InputHandler, target: LayoutTarget) -> u64 {
        handler.open_layout_switch(ConnId::Local, target);
        handler.layout_request
    }

    fn layout_switch_handler_for(target: LayoutTarget) -> InputHandler {
        let mut handler = InputHandler::with_defaults();
        handler.mode = Mode::Command;
        let request = open_layout_switch(&mut handler, target);
        let overlay = handler.layout_switch.as_mut().expect("opened");
        assert!(overlay.apply_from(
            &ConnId::Local,
            request,
            layout_names(),
            "master".to_string(),
            false
        ));
        handler
    }

    fn layout_switch_handler() -> InputHandler {
        layout_switch_handler_for(LayoutTarget::Tab)
    }

    fn layout_names() -> Vec<String> {
        ["bsp", "master", "monocle"].map(String::from).to_vec()
    }

    #[test]
    fn the_layout_switcher_starts_on_the_current_layout_and_sends_the_pick() {
        let mut handler = layout_switch_handler();
        assert_eq!(
            handler.handle_key(make_key(KeyCode::Char('j'), KeyModifiers::NONE)),
            InputAction::LayoutSwitchUpdate
        );
        assert_eq!(
            handler.handle_key(make_key(KeyCode::Enter, KeyModifiers::NONE)),
            InputAction::LayoutSwitchConfirm {
                conn: ConnId::Local,
                target: LayoutTarget::Tab,
                name: "monocle".to_string()
            }
        );
        assert!(handler.layout_switch.is_none());
        assert_eq!(handler.mode, Mode::Normal);
    }

    #[test]
    fn a_tab_switcher_asks_for_and_sets_the_tab_layout() {
        let mut handler = InputHandler::with_defaults();
        assert!(matches!(
            handler.open_layout_switch(ConnId::Local, LayoutTarget::Tab),
            crate::protocol::ClientMessage::ListLayouts { request: 1 }
        ));
        assert!(matches!(
            LayoutTarget::Tab.set_request("rows".to_string()),
            crate::protocol::ClientMessage::Command(RemuxCommand::LayoutSet(ref name)) if name == "rows"
        ));
    }

    #[test]
    fn a_view_switcher_asks_for_and_sets_the_view_layout() {
        let mut handler = InputHandler::with_defaults();
        assert!(matches!(
            handler.open_layout_switch(ConnId::Local, LayoutTarget::View(5)),
            crate::protocol::ClientMessage::ListViewLayouts { request: 1, id: 5 }
        ));
        assert!(matches!(
            LayoutTarget::View(5).set_request("rows".to_string()),
            crate::protocol::ClientMessage::ViewSetLayout { id: 5, ref name } if name == "rows"
        ));
    }

    #[test]
    fn the_view_switcher_confirms_the_pick_for_its_view() {
        let mut handler = layout_switch_handler_for(LayoutTarget::View(5));
        handler.handle_key(make_key(KeyCode::Char('k'), KeyModifiers::NONE));
        assert_eq!(
            handler.handle_key(make_key(KeyCode::Char('l'), KeyModifiers::NONE)),
            InputAction::LayoutSwitchConfirm {
                conn: ConnId::Local,
                target: LayoutTarget::View(5),
                name: "bsp".to_string()
            }
        );
        assert!(handler.layout_switch.is_none());
    }

    /// The text of every row the switcher paints, top to bottom.
    fn layout_switch_rows(handler: &InputHandler) -> Vec<String> {
        let theme = crate::config::theme::Theme::default();
        let cmds = handler
            .layout_switch
            .as_ref()
            .expect("open")
            .render(80, 24, &theme);
        let mut rows: Vec<(u16, String)> = cmds
            .into_iter()
            .filter(|c| c.text.trim_start().starts_with(['*', ' ']) && !c.text.trim().is_empty())
            .map(|c| (c.y, c.text.trim().to_string()))
            .collect();
        rows.sort();
        rows.into_iter().map(|(_, t)| t).collect()
    }

    fn custom_view_switch_handler() -> InputHandler {
        let mut handler = InputHandler::with_defaults();
        assert_eq!(
            handler.handle_key(make_key(KeyCode::Char('g'), KeyModifiers::ALT)),
            InputAction::LayoutSwitchOpen
        );
        let request = open_layout_switch(&mut handler, LayoutTarget::View(5));
        let overlay = handler.layout_switch.as_mut().expect("opened");
        assert!(overlay.apply_from(
            &ConnId::Local,
            request,
            layout_names(),
            "custom".to_string(),
            false
        ));
        handler
    }

    #[test]
    fn alt_g_enter_on_a_hand_arranged_view_sends_nothing() {
        let mut handler = custom_view_switch_handler();
        assert!(
            layout_switch_rows(&handler)
                .iter()
                .any(|r| r == "* custom (current)"),
            "{:?}",
            layout_switch_rows(&handler)
        );
        assert_eq!(
            handler.handle_key(make_key(KeyCode::Enter, KeyModifiers::NONE)),
            InputAction::LayoutSwitchClose
        );
        assert!(handler.layout_switch.is_none());
        assert_eq!(handler.mode, Mode::Normal);
    }

    #[test]
    fn the_first_move_on_a_hand_arranged_view_highlights_a_layout() {
        let mut handler = custom_view_switch_handler();
        assert_eq!(
            handler.handle_key(make_key(KeyCode::Char('j'), KeyModifiers::NONE)),
            InputAction::LayoutSwitchUpdate
        );
        assert_eq!(
            handler.handle_key(make_key(KeyCode::Enter, KeyModifiers::NONE)),
            InputAction::LayoutSwitchConfirm {
                conn: ConnId::Local,
                target: LayoutTarget::View(5),
                name: "bsp".to_string()
            }
        );

        let mut handler = custom_view_switch_handler();
        handler.handle_key(make_key(KeyCode::Char('k'), KeyModifiers::NONE));
        assert_eq!(
            handler.handle_key(make_key(KeyCode::Char('l'), KeyModifiers::NONE)),
            InputAction::LayoutSwitchConfirm {
                conn: ConnId::Local,
                target: LayoutTarget::View(5),
                name: "monocle".to_string()
            }
        );
    }

    #[test]
    fn the_layout_switcher_ignores_another_connections_list() {
        let mut overlay = LayoutSwitchOverlay::new(ConnId::Local, LayoutTarget::Tab, 1);
        assert!(!overlay.apply_from(
            &ConnId::Remote("mini".to_string()),
            1,
            vec!["grid".to_string()],
            "grid".to_string(),
            false
        ));
        assert_eq!(overlay.choice(), None);
    }

    #[test]
    fn enter_before_the_list_arrives_closes_the_layout_switcher() {
        let mut handler = InputHandler::with_defaults();
        handler.mode = Mode::Command;
        handler.open_layout_switch(ConnId::Local, LayoutTarget::Tab);
        assert_eq!(
            handler.handle_key(make_key(KeyCode::Enter, KeyModifiers::NONE)),
            InputAction::LayoutSwitchClose
        );
        assert!(handler.layout_switch.is_none());
    }

    #[test]
    fn the_layout_switcher_offers_nothing_while_the_popup_is_open() {
        let mut handler = InputHandler::with_defaults();
        handler.mode = Mode::Command;
        let request = open_layout_switch(&mut handler, LayoutTarget::Tab);
        let overlay = handler.layout_switch.as_mut().expect("opened");
        assert!(overlay.apply_from(&ConnId::Local, request, Vec::new(), "bsp".to_string(), true));
        assert_eq!(overlay.why_empty, Some(POPUP_OPEN));
        assert_eq!(
            handler.handle_key(make_key(KeyCode::Enter, KeyModifiers::NONE)),
            InputAction::LayoutSwitchClose
        );
        assert!(handler.layout_switch.is_none());
    }

    /// Alt-g, Esc, Alt-g sends two `ListLayouts` before either reply arrives.
    /// The first reply answers the closed open: taking it would reset the
    /// highlight, so Enter would apply a layout the user did not pick.
    #[test]
    fn the_layout_switcher_takes_only_the_reply_to_its_own_open() {
        let mut handler = InputHandler::with_defaults();
        let alt_g = make_key(KeyCode::Char('g'), KeyModifiers::ALT);
        assert_eq!(handler.handle_key(alt_g), InputAction::LayoutSwitchOpen);
        let first = open_layout_switch(&mut handler, LayoutTarget::Tab);
        assert_eq!(
            handler.handle_key(make_key(KeyCode::Esc, KeyModifiers::NONE)),
            InputAction::LayoutSwitchClose
        );
        assert_eq!(handler.handle_key(alt_g), InputAction::LayoutSwitchOpen);
        let second = open_layout_switch(&mut handler, LayoutTarget::Tab);
        assert_ne!(first, second);

        let reply = |handler: &mut InputHandler, request: u64| {
            handler.layout_switch.as_mut().expect("open").apply_from(
                &ConnId::Local,
                request,
                layout_names(),
                "bsp".to_string(),
                false,
            )
        };
        assert!(!reply(&mut handler, first), "the first reply is stale");
        assert_eq!(handler.layout_switch.as_ref().expect("open").choice(), None);
        assert!(reply(&mut handler, second));
        handler.handle_key(make_key(KeyCode::Char('j'), KeyModifiers::NONE));
        assert!(!reply(&mut handler, first), "a late stale reply");
        assert_eq!(
            handler.handle_key(make_key(KeyCode::Enter, KeyModifiers::NONE)),
            InputAction::LayoutSwitchConfirm {
                conn: ConnId::Local,
                target: LayoutTarget::Tab,
                name: "master".to_string()
            }
        );
    }

    #[test]
    fn the_agent_switcher_lists_like_the_panel_local_first_host_prefixed() {
        let handler = agent_switch_handler();
        let theme = crate::config::theme::Theme::default();
        let cmds = handler
            .agent_switch
            .as_ref()
            .unwrap()
            .render(80, 24, &theme);
        assert_eq!(
            agent_rows(&cmds),
            vec![
                " \u{25CF} claude a/0",
                " \u{25CF} claude b/0",
                " \u{25CF} claude pi:far/0"
            ]
        );
    }

    #[test]
    fn j_then_enter_jumps_to_that_pane_on_that_server() {
        let mut handler = agent_switch_handler();
        handler.handle_key(char_key('j'));
        handler.handle_key(char_key('j'));
        let action = handler.handle_key(enter_key());
        assert_eq!(
            action,
            InputAction::AgentSwitchConfirm(crate::client::tree_model::JumpTarget::Pane {
                conn: remote("pi"),
                session: "far".to_string(),
                tab_index: 0,
                pane_id: 1,
                hide_popup: false,
            })
        );
        assert!(handler.agent_switch.is_none());
        assert_eq!(handler.mode, Mode::Normal);
    }

    #[test]
    fn k_wraps_and_g_and_shift_g_reach_the_ends() {
        let mut handler = agent_switch_handler();
        handler.handle_key(char_key('k'));
        assert_eq!(handler.agent_switch.as_ref().unwrap().nav.selected(), 2);
        handler.handle_key(char_key('g'));
        assert_eq!(handler.agent_switch.as_ref().unwrap().nav.selected(), 0);
        handler.handle_key(char_key('G'));
        assert_eq!(handler.agent_switch.as_ref().unwrap().nav.selected(), 2);
    }

    /// No type-to-filter: a printable key is swallowed. It neither narrows the
    /// list nor reaches the pane, and the overlay stays open.
    #[test]
    fn a_printable_key_neither_filters_nor_leaks() {
        let mut handler = agent_switch_handler();
        let theme = crate::config::theme::Theme::default();
        let before = agent_rows(
            &handler
                .agent_switch
                .as_ref()
                .unwrap()
                .render(80, 24, &theme),
        );
        let action = handler.handle_key(char_key('x'));
        assert_eq!(action, InputAction::None);
        let after = agent_rows(
            &handler
                .agent_switch
                .as_ref()
                .unwrap()
                .render(80, 24, &theme),
        );
        assert_eq!(before, after);
        assert!(handler.agent_switch.is_some());
    }

    #[test]
    fn esc_closes_the_agent_switcher() {
        let mut handler = agent_switch_handler();
        assert_eq!(handler.handle_key(esc_key()), InputAction::AgentSwitchClose);
        assert!(handler.agent_switch.is_none());
        assert_eq!(handler.mode, Mode::Normal);
    }

    #[test]
    fn the_agent_switcher_selection_follows_its_agent_across_a_refresh() {
        use crate::protocol::AgentState;
        let mut handler = agent_switch_handler();
        handler.handle_key(char_key('j'));
        // Local pane 1 goes away, so pane 2 slides into the selected index's
        // neighbour. The selection must stay on pane 2 by identity.
        handler.agent_switch.as_mut().unwrap().apply_agents(
            &ConnId::Local,
            &[agent(2, "b", AgentState::NeedsInput)],
            true,
        );
        match handler.handle_key(enter_key()) {
            InputAction::AgentSwitchConfirm(t) => assert_eq!(t.conn(), &ConnId::Local),
            other => panic!("expected a confirm, got {other:?}"),
        }
    }

    fn empty_agent_switch_handler() -> InputHandler {
        let mut handler = InputHandler::with_defaults();
        handler.mode = Mode::Command;
        handler.agent_switch = Some(AgentSwitchOverlay::new(
            crate::client::sidebar::agents::AgentRoster::new(),
            false,
            crate::config::theme::CompositorTheme::default(),
        ));
        handler
    }

    #[test]
    fn a_remote_list_that_answers_first_does_not_drag_the_cursor_to_the_end() {
        use crate::protocol::AgentState;
        let mut handler = empty_agent_switch_handler();
        let sw = handler.agent_switch.as_mut().unwrap();
        sw.apply_agents(&remote("pi"), &[agent(1, "far", AgentState::Working)], true);
        sw.apply_agents(
            &ConnId::Local,
            &[
                agent(1, "a", AgentState::Idle),
                agent(2, "b", AgentState::NeedsInput),
            ],
            true,
        );
        assert_eq!(sw.nav.selected(), 0);
        match handler.handle_key(enter_key()) {
            InputAction::AgentSwitchConfirm(t) => assert_eq!(t.conn(), &ConnId::Local),
            other => panic!("expected a confirm, got {other:?}"),
        }
    }

    #[test]
    fn a_late_list_keeps_the_agent_the_user_moved_to() {
        use crate::protocol::AgentState;
        let mut handler = empty_agent_switch_handler();
        handler.agent_switch.as_mut().unwrap().apply_agents(
            &remote("pi"),
            &[agent(1, "far", AgentState::Working)],
            true,
        );
        handler.handle_key(char_key('G'));
        handler.agent_switch.as_mut().unwrap().apply_agents(
            &ConnId::Local,
            &[agent(1, "a", AgentState::Idle)],
            true,
        );
        assert_eq!(handler.agent_switch.as_ref().unwrap().nav.selected(), 1);
        match handler.handle_key(enter_key()) {
            InputAction::AgentSwitchConfirm(t) => assert_eq!(t.conn(), &remote("pi")),
            other => panic!("expected a confirm, got {other:?}"),
        }
    }

    fn row_bg_and_marker(
        cmds: &[crate::client::whichkey::DrawCommand],
        label: &str,
    ) -> (crossterm::style::Color, crossterm::style::Color) {
        let row = cmds.iter().find(|c| c.text.contains(label)).unwrap();
        let marker = cmds
            .iter()
            .find(|c| c.y == row.y && c.text == "\u{25CF}")
            .unwrap();
        (row.bg, marker.fg)
    }

    #[test]
    fn the_state_marker_takes_the_panels_state_colour() {
        use crate::client::renderer::cell_color_to_crossterm;
        let handler = agent_switch_handler();
        let ct = crate::config::theme::CompositorTheme::default();
        let cmds = handler.agent_switch.as_ref().unwrap().render(
            80,
            24,
            &crate::config::theme::Theme::default(),
        );
        assert_eq!(
            row_bg_and_marker(&cmds, "claude b/0").1,
            cell_color_to_crossterm(&ct.tab_bell_fg)
        );
        assert_eq!(
            row_bg_and_marker(&cmds, "pi:far/0").1,
            cell_color_to_crossterm(&ct.tab_activity_fg)
        );
    }

    #[test]
    fn the_current_pane_row_gets_the_current_background_unless_selected() {
        use crate::client::renderer::cell_color_to_crossterm;
        let mut handler = agent_switch_handler();
        let ct = crate::config::theme::CompositorTheme::default();
        let theme = crate::config::theme::Theme::default();
        let current_bg = cell_color_to_crossterm(&ct.sidebar_current_bg);
        let sw = handler.agent_switch.as_mut().unwrap();
        // The REMOTE's pane 1, not the local one: identity is (conn, pane).
        sw.set_current(Some((remote("pi"), 1)));
        let cmds = sw.render(80, 24, &theme);
        assert_eq!(row_bg_and_marker(&cmds, "pi:far/0").0, current_bg);
        assert_ne!(row_bg_and_marker(&cmds, "claude a/0").0, current_bg);
        // Selected AND current: the selection bar wins, the marker keeps its
        // state colour.
        handler.handle_key(char_key('G'));
        let cmds = handler
            .agent_switch
            .as_ref()
            .unwrap()
            .render(80, 24, &theme);
        let (bg, fg) = row_bg_and_marker(&cmds, "pi:far/0");
        assert_eq!(bg, theme.whichkey_fg, "the selection bar");
        assert_eq!(fg, cell_color_to_crossterm(&ct.tab_activity_fg));
    }

    #[test]
    fn an_empty_answer_says_no_agents_and_a_blind_server_says_so() {
        let mut roster = crate::client::sidebar::agents::AgentRoster::new();
        roster.apply(&ConnId::Local, &[], true);
        roster.apply(&remote("mac"), &[], false);
        let sw = AgentSwitchOverlay::new(
            roster,
            true,
            crate::config::theme::CompositorTheme::default(),
        );
        let cmds = sw.render(80, 24, &crate::config::theme::Theme::default());
        let text: Vec<&str> = cmds.iter().map(|c| c.text.trim_end()).collect();
        assert!(text.contains(&"  no agents"), "{text:?}");
        assert!(text.contains(&"  mac: no detection"), "{text:?}");
    }

    #[test]
    fn enter_on_an_empty_switcher_closes_it() {
        let mut handler = InputHandler::with_defaults();
        handler.agent_switch = Some(AgentSwitchOverlay::new(
            crate::client::sidebar::agents::AgentRoster::new(),
            false,
            crate::config::theme::CompositorTheme::default(),
        ));
        assert_eq!(
            handler.handle_key(enter_key()),
            InputAction::AgentSwitchClose
        );
        assert!(handler.agent_switch.is_none());
    }

    fn press_after_prefix(handler: &mut InputHandler, keys: &[KeyEvent]) -> InputAction {
        handler.handle_key(ctrl_key('a'));
        let mut last = InputAction::None;
        for key in keys {
            last = handler.handle_key(*key);
        }
        last
    }

    #[test]
    fn an_arrow_after_the_prefix_does_what_its_letter_does() {
        let arrows = [
            ('h', KeyCode::Left),
            ('j', KeyCode::Down),
            ('k', KeyCode::Up),
            ('l', KeyCode::Right),
        ];
        for (letter, code) in arrows {
            for (shifted, modifiers) in [
                (letter, KeyModifiers::NONE),
                (letter.to_ascii_uppercase(), KeyModifiers::SHIFT),
            ] {
                let mut by_letter = InputHandler::with_defaults();
                let expected =
                    press_after_prefix(&mut by_letter, &[char_key('p'), char_key(shifted)]);
                let mut by_arrow = InputHandler::with_defaults();
                let got =
                    press_after_prefix(&mut by_arrow, &[char_key('p'), make_key(code, modifiers)]);
                assert_eq!(got, expected, "p {shifted} vs {code:?} {modifiers:?}");
                assert_ne!(
                    got,
                    InputAction::ModeChanged(Mode::Normal),
                    "p {shifted} did nothing"
                );
                assert_eq!(by_arrow.mode, by_letter.mode);
            }
        }
    }

    #[test]
    fn arrows_keep_the_sticky_resize_menu_open() {
        let mut handler = InputHandler::with_defaults();
        let first = press_after_prefix(
            &mut handler,
            &[
                char_key('p'),
                char_key('R'),
                make_key(KeyCode::Left, KeyModifiers::NONE),
            ],
        );
        match first {
            InputAction::ExecuteAndShowWhichKey {
                command, entries, ..
            } => {
                assert_eq!(command, RemuxCommand::ResizeLeft(5));
                let keys: Vec<&str> = entries.iter().map(|(k, _)| k.as_str()).collect();
                assert!(keys.contains(&"h/\u{2190}"), "{keys:?}");
            }
            other => panic!("expected ExecuteAndShowWhichKey, got {other:?}"),
        }
        assert_eq!(handler.mode, Mode::Command);
        for (code, want) in [
            (KeyCode::Down, RemuxCommand::ResizeDown(5)),
            (KeyCode::Up, RemuxCommand::ResizeUp(5)),
            (KeyCode::Right, RemuxCommand::ResizeRight(5)),
        ] {
            match handler.handle_key(make_key(code, KeyModifiers::NONE)) {
                InputAction::ExecuteAndShowWhichKey { command, .. } => assert_eq!(command, want),
                other => panic!("{code:?}: expected a sticky resize, got {other:?}"),
            }
        }
        assert_eq!(handler.keybinding_state.path(), tree_path("pR"));
        assert_eq!(
            handler.handle_key(esc_key()),
            InputAction::ModeChanged(Mode::Normal)
        );
    }

    #[test]
    fn an_unbound_arrow_at_the_root_ends_the_chord() {
        let mut handler = InputHandler::with_defaults();
        let action =
            press_after_prefix(&mut handler, &[make_key(KeyCode::Left, KeyModifiers::NONE)]);
        assert_eq!(action, InputAction::ModeChanged(Mode::Normal));
        assert_eq!(handler.mode, Mode::Normal);
    }

    #[test]
    fn alt_arrows_focus_and_alt_shift_arrows_move_in_normal_mode() {
        let alt_shift = KeyModifiers::ALT | KeyModifiers::SHIFT;
        for (code, focus, mv) in [
            (
                KeyCode::Left,
                RemuxCommand::PaneFocusLeft,
                RemuxCommand::PaneMoveLeft,
            ),
            (
                KeyCode::Down,
                RemuxCommand::PaneFocusDown,
                RemuxCommand::PaneMoveDown,
            ),
            (
                KeyCode::Up,
                RemuxCommand::PaneFocusUp,
                RemuxCommand::PaneMoveUp,
            ),
            (
                KeyCode::Right,
                RemuxCommand::PaneFocusRight,
                RemuxCommand::PaneMoveRight,
            ),
        ] {
            let mut handler = InputHandler::with_defaults();
            assert_eq!(
                handler.handle_key(make_key(code, KeyModifiers::ALT)),
                InputAction::Execute(focus)
            );
            assert_eq!(
                handler.handle_key(make_key(code, alt_shift)),
                InputAction::Execute(mv)
            );
            assert_eq!(handler.mode, Mode::Normal);
        }
    }
}

#[cfg(test)]
mod tab_picker_tests {
    use super::*;
    use crate::protocol::{FolderTreeEntry, PaneTreeEntry, SessionTreeEntry, TabTreeEntry};
    use crossterm::event::{KeyEventKind, KeyEventState};

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent {
            code,
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        }
    }

    fn tab(id: u64, name: &str, active: bool, panes: usize) -> TabTreeEntry {
        TabTreeEntry {
            id,
            name: name.to_string(),
            panes: (0..panes as u64)
                .map(|p| PaneTreeEntry {
                    id: id * 100 + p,
                    name: String::new(),
                    is_focused: p == 0,
                    cwd: None,
                })
                .collect(),
            is_active: active,
        }
    }

    fn session(name: &str, current: bool, tabs: Vec<TabTreeEntry>) -> SessionTreeEntry {
        SessionTreeEntry {
            name: name.to_string(),
            tabs,
            client_count: 1,
            is_current: current,
        }
    }

    fn picker_with(tabs: Vec<TabTreeEntry>) -> (TabPickerOverlay, TabPickerTree) {
        picker_with_sessions(vec![session("main", true, tabs)])
    }

    fn picker_with_sessions(sessions: Vec<SessionTreeEntry>) -> (TabPickerOverlay, TabPickerTree) {
        let mut p = TabPickerOverlay::new(ConnId::Local);
        let verdict = p.apply_tree(&[], &sessions);
        (p, verdict)
    }

    fn row_texts(p: &TabPickerOverlay) -> Vec<String> {
        let theme = crate::config::theme::Theme::default();
        p.render(60, 30, &theme)
            .into_iter()
            .map(|c| c.text.trim().to_string())
            .filter(|t| !t.is_empty() && !t.starts_with(BOX_VERTICAL))
            .collect()
    }

    /// The rows between the title and the bottom border: headers as
    /// `[name]`, items as their text.
    fn listing(p: &TabPickerOverlay) -> Vec<String> {
        row_texts(p)
            .into_iter()
            .filter_map(|t| {
                if t.contains("Move pane to tab") || t.starts_with('╰') {
                    None
                } else if let Some(rest) = t.strip_prefix(BOX_HORIZONTAL) {
                    Some(format!(
                        "[{}]",
                        rest.trim_matches(|c: char| c == BOX_HORIZONTAL || c == ' ')
                    ))
                } else {
                    Some(t)
                }
            })
            .collect()
    }

    fn key_of(session: &str, tab: Option<u64>) -> (String, Option<u64>) {
        (session.to_string(), tab)
    }

    fn handler_with(p: TabPickerOverlay) -> InputHandler {
        let mut h = InputHandler::with_defaults();
        h.mode = Mode::Command;
        h.tab_picker = Some(p);
        h
    }

    #[test]
    fn lists_the_new_tab_row_then_every_tab_but_the_source() {
        let (p, verdict) = picker_with(vec![
            tab(1, "one", false, 1),
            tab(2, "two", true, 2),
            tab(3, "three", false, 1),
        ]);
        assert_eq!(verdict, TabPickerTree::Offer);
        assert_eq!(
            listing(&p),
            vec!["[main]", "+ new tab", "1: one", "3: three"]
        );
        assert!(row_texts(&p).iter().any(|t| t.contains("Move pane to tab")));
    }

    #[test]
    fn lists_the_current_session_first_then_the_others() {
        let mut p = TabPickerOverlay::new(ConnId::Local);
        let verdict = p.apply_tree(
            &[FolderTreeEntry {
                name: "work".to_string(),
                sessions: vec![session(
                    "beta",
                    false,
                    vec![tab(7, "x", true, 1), tab(8, "y", false, 1)],
                )],
            }],
            &[
                session("alpha", false, vec![tab(5, "solo", true, 1)]),
                session(
                    "main",
                    true,
                    vec![tab(1, "one", true, 1), tab(2, "two", false, 1)],
                ),
            ],
        );
        assert_eq!(verdict, TabPickerTree::Offer);
        assert_eq!(
            listing(&p),
            vec![
                "[main]",
                "+ new tab",
                "2: two",
                "[beta]",
                "+ new tab",
                "1: x",
                "2: y",
                "[alpha]",
                "+ new tab",
                "1: solo",
            ]
        );
        assert_eq!(
            p.keys(),
            vec![
                key_of("main", None),
                key_of("main", Some(2)),
                key_of("beta", None),
                key_of("beta", Some(7)),
                key_of("beta", Some(8)),
                key_of("alpha", None),
                key_of("alpha", Some(5)),
            ]
        );
    }

    #[test]
    fn omits_the_current_sessions_new_tab_when_it_is_the_sole_pane_of_the_sole_tab() {
        let (p, verdict) = picker_with_sessions(vec![
            session("main", true, vec![tab(1, "one", true, 1)]),
            session("other", false, vec![tab(4, "four", true, 1)]),
        ]);
        assert_eq!(verdict, TabPickerTree::Offer);
        assert_eq!(
            listing(&p),
            vec!["[main]", "[other]", "+ new tab", "1: four"]
        );
        assert!(!p.keys().contains(&key_of("main", None)));
    }

    #[test]
    fn keeps_the_current_sessions_new_tab_when_its_tab_has_another_pane() {
        let (p, _) = picker_with_sessions(vec![
            session("main", true, vec![tab(1, "one", true, 2)]),
            session("other", false, vec![tab(4, "four", true, 1)]),
        ]);
        assert!(p.keys().contains(&key_of("main", None)));
    }

    #[test]
    fn offers_other_sessions_when_the_current_one_has_nothing() {
        let (p, verdict) = picker_with_sessions(vec![
            session("main", true, vec![tab(1, "one", true, 1)]),
            session("other", false, vec![tab(4, "four", true, 1)]),
        ]);
        assert_eq!(verdict, TabPickerTree::Offer);
        assert_eq!(
            p.target(),
            Some(key_of("other", Some(4))),
            "the highlight starts on the other session's first tab"
        );
    }

    #[test]
    fn is_nothing_only_with_no_other_session_and_nothing_to_offer() {
        let (_, alone) = picker_with(vec![tab(1, "one", true, 1)]);
        assert_eq!(alone, TabPickerTree::Nothing);
        let (_, with_other) = picker_with_sessions(vec![
            session("main", true, vec![tab(1, "one", true, 1)]),
            session("other", false, vec![tab(4, "four", true, 1)]),
        ]);
        assert_eq!(with_other, TabPickerTree::Offer);
    }

    #[test]
    fn highlight_starts_on_the_first_existing_tab() {
        let (p, _) = picker_with(vec![tab(1, "one", true, 1), tab(2, "two", false, 1)]);
        assert_eq!(p.target(), Some(key_of("main", Some(2))));
    }

    #[test]
    fn highlight_starts_on_new_tab_when_no_other_tab_exists() {
        let (p, verdict) = picker_with(vec![tab(1, "one", true, 2)]);
        assert_eq!(verdict, TabPickerTree::Offer);
        assert_eq!(p.target(), Some(key_of("main", None)));
    }

    #[test]
    fn highlight_prefers_the_current_sessions_new_tab_over_another_session() {
        let (p, _) = picker_with_sessions(vec![
            session("main", true, vec![tab(1, "one", true, 2)]),
            session("other", false, vec![tab(4, "four", true, 1)]),
        ]);
        assert_eq!(p.target(), Some(key_of("main", None)));
    }

    #[test]
    fn one_tab_holding_one_pane_offers_nothing() {
        let (_, verdict) = picker_with(vec![tab(1, "one", true, 1)]);
        assert_eq!(verdict, TabPickerTree::Nothing);
    }

    #[test]
    fn a_tree_without_a_current_session_offers_nothing() {
        let mut p = TabPickerOverlay::new(ConnId::Local);
        let verdict = p.apply_tree(
            &[],
            &[session(
                "main",
                false,
                vec![tab(1, "one", true, 1), tab(2, "two", false, 1)],
            )],
        );
        assert_eq!(verdict, TabPickerTree::Nothing);
    }

    #[test]
    fn highlight_follows_the_tab_id_across_a_refresh() {
        let (mut p, _) = picker_with(vec![
            tab(1, "src", true, 1),
            tab(2, "dup", false, 1),
            tab(3, "dup", false, 1),
        ]);
        p.navigate(crate::client::sidebar::nav::NavKey::Down);
        assert_eq!(p.target(), Some(key_of("main", Some(3))));

        p.apply_tree(
            &[],
            &[session(
                "main",
                true,
                vec![
                    tab(1, "src", true, 1),
                    tab(9, "dup", false, 1),
                    tab(2, "dup", false, 1),
                    tab(3, "dup", false, 1),
                ],
            )],
        );
        assert_eq!(p.target(), Some(key_of("main", Some(3))));
    }

    #[test]
    fn highlight_follows_the_session_and_tab_identity_across_a_refresh() {
        let (mut p, _) = picker_with_sessions(vec![
            session(
                "main",
                true,
                vec![tab(1, "src", true, 1), tab(2, "two", false, 1)],
            ),
            session("other", false, vec![tab(4, "four", true, 1)]),
        ]);
        p.navigate(crate::client::sidebar::nav::NavKey::Last);
        assert_eq!(p.target(), Some(key_of("other", Some(4))));
        p.navigate(crate::client::sidebar::nav::NavKey::Up);
        assert_eq!(p.target(), Some(key_of("other", None)));

        // A session sorted before `other` appears, and so does a new tab in
        // the current session: every index shifts, the identity does not.
        p.apply_tree(
            &[],
            &[
                session("aaa", false, vec![tab(9, "nine", true, 1)]),
                session(
                    "main",
                    true,
                    vec![
                        tab(1, "src", true, 1),
                        tab(2, "two", false, 1),
                        tab(3, "three", false, 1),
                    ],
                ),
                session("other", false, vec![tab(4, "four", true, 1)]),
            ],
        );
        assert_eq!(p.target(), Some(key_of("other", None)));
    }

    #[test]
    fn header_rows_are_not_selectable() {
        let (mut p, _) = picker_with_sessions(vec![
            session(
                "main",
                true,
                vec![tab(1, "src", true, 1), tab(2, "two", false, 1)],
            ),
            session("other", false, vec![tab(4, "four", true, 1)]),
        ]);
        let mut seen = Vec::new();
        p.navigate(crate::client::sidebar::nav::NavKey::First);
        for _ in 0..p.keys().len() {
            seen.push(p.target().expect("loaded"));
            p.navigate(crate::client::sidebar::nav::NavKey::Down);
        }
        assert_eq!(seen, p.keys(), "j walks every item and nothing else");
        let highlighted: Vec<String> = {
            let theme = crate::config::theme::Theme::default();
            p.render(60, 30, &theme)
                .into_iter()
                .filter(|c| c.text.trim().starts_with(BOX_HORIZONTAL))
                .map(|c| c.text)
                .collect()
        };
        assert_eq!(
            highlighted.len(),
            2,
            "one rule per session: {highlighted:?}"
        );
    }

    #[test]
    fn enter_while_loading_does_nothing_and_keeps_the_picker_open() {
        let mut h = handler_with(TabPickerOverlay::new(ConnId::Local));
        assert_eq!(h.handle_key(key(KeyCode::Enter)), InputAction::None);
        assert!(h.tab_picker.is_some());
        assert_eq!(h.mode, Mode::Command);
        assert!(row_texts(h.tab_picker.as_ref().expect("picker"))
            .iter()
            .any(|t| t == "loading..."));
    }

    #[test]
    fn enter_sends_the_highlighted_tab_to_the_pinned_connection() {
        let mut p = TabPickerOverlay::new(ConnId::Remote("mini".into()));
        p.apply_tree(
            &[],
            &[session(
                "main",
                true,
                vec![
                    tab(1, "a", false, 1),
                    tab(2, "b", true, 1),
                    tab(3, "c", false, 1),
                ],
            )],
        );
        let mut h = handler_with(p);
        assert_eq!(
            h.handle_key(key(KeyCode::Char('j'))),
            InputAction::TabPickerUpdate
        );
        assert_eq!(
            h.handle_key(key(KeyCode::Enter)),
            InputAction::TabPickerConfirm {
                conn: ConnId::Remote("mini".into()),
                session: "main".to_string(),
                tab_id: Some(3),
                current: "main".to_string(),
                pane: None,
            }
        );
        assert!(h.tab_picker.is_none());
        assert_eq!(h.mode, Mode::Normal);
    }

    #[test]
    fn a_picker_opened_for_a_pane_confirms_with_that_pane() {
        let tree = [session(
            "main",
            true,
            vec![tab(1, "a", true, 2), tab(2, "b", false, 1)],
        )];
        let mut p = TabPickerOverlay::for_pane(ConnId::Local, Some(9));
        p.apply_tree(&[], &tree);
        let mut h = handler_with(p);
        assert_eq!(
            h.handle_key(key(KeyCode::Enter)),
            InputAction::TabPickerConfirm {
                conn: ConnId::Local,
                session: "main".to_string(),
                tab_id: Some(2),
                current: "main".to_string(),
                pane: Some(9),
            }
        );
        let mut p = TabPickerOverlay::new(ConnId::Local);
        p.apply_tree(&[], &tree);
        let mut h = handler_with(p);
        assert!(matches!(
            h.handle_key(key(KeyCode::Enter)),
            InputAction::TabPickerConfirm { pane: None, .. }
        ));
    }

    #[test]
    fn enter_confirms_with_the_rows_session() {
        let (p, _) = picker_with_sessions(vec![
            session(
                "main",
                true,
                vec![tab(1, "src", true, 1), tab(2, "two", false, 1)],
            ),
            session("other", false, vec![tab(4, "four", true, 1)]),
        ]);
        let mut h = handler_with(p);
        h.handle_key(key(KeyCode::Char('G')));
        assert_eq!(
            h.handle_key(key(KeyCode::Enter)),
            InputAction::TabPickerConfirm {
                conn: ConnId::Local,
                session: "other".to_string(),
                tab_id: Some(4),
                current: "main".to_string(),
                pane: None,
            }
        );

        let (p, _) = picker_with_sessions(vec![
            session(
                "main",
                true,
                vec![tab(1, "src", true, 1), tab(2, "two", false, 1)],
            ),
            session("other", false, vec![tab(4, "four", true, 1)]),
        ]);
        let mut h = handler_with(p);
        h.handle_key(key(KeyCode::Char('G')));
        h.handle_key(key(KeyCode::Char('k')));
        assert_eq!(
            h.handle_key(key(KeyCode::Enter)),
            InputAction::TabPickerConfirm {
                conn: ConnId::Local,
                session: "other".to_string(),
                tab_id: None,
                current: "main".to_string(),
                pane: None,
            }
        );
    }

    #[test]
    fn enter_on_the_new_tab_row_asks_for_a_new_tab() {
        let (p, _) = picker_with(vec![tab(1, "one", true, 1), tab(2, "two", false, 1)]);
        let mut h = handler_with(p);
        assert_eq!(h.handle_key(key(KeyCode::Up)), InputAction::TabPickerUpdate);
        assert_eq!(
            h.handle_key(key(KeyCode::Enter)),
            InputAction::TabPickerConfirm {
                conn: ConnId::Local,
                session: "main".to_string(),
                tab_id: None,
                current: "main".to_string(),
                pane: None,
            }
        );
    }

    #[test]
    fn esc_and_q_close_without_a_move() {
        for code in [KeyCode::Esc, KeyCode::Char('q')] {
            let (p, _) = picker_with(vec![tab(1, "one", true, 1), tab(2, "two", false, 1)]);
            let mut h = handler_with(p);
            assert_eq!(h.handle_key(key(code)), InputAction::TabPickerClose);
            assert!(h.tab_picker.is_none());
            assert_eq!(h.mode, Mode::Normal);
        }
    }

    #[test]
    fn an_unused_key_is_swallowed() {
        let (p, _) = picker_with(vec![tab(1, "one", true, 1), tab(2, "two", false, 1)]);
        let mut h = handler_with(p);
        assert_eq!(h.handle_key(key(KeyCode::Char('x'))), InputAction::None);
        assert!(h.tab_picker.is_some());
    }

    #[test]
    fn a_picker_pinned_to_local_ignores_a_remote_tree_and_confirms_to_local() {
        let mut p = TabPickerOverlay::new(ConnId::Local);
        p.apply_tree_from(
            &ConnId::Local,
            &[],
            &[
                session(
                    "main",
                    true,
                    vec![tab(1, "src", true, 1), tab(2, "two", false, 1)],
                ),
                session("other", false, vec![tab(4, "four", true, 1)]),
            ],
        );
        let before = p.keys();

        let remote = ConnId::Remote("x".into());
        assert_eq!(
            p.apply_tree_from(
                &remote,
                &[],
                &[session("remote-only", true, vec![tab(9, "far", true, 2)])],
            ),
            None,
            "a tree from another connection is not this picker's"
        );
        assert_eq!(p.keys(), before, "and changes nothing");
        assert!(!listing(&p).iter().any(|r| r.contains("remote-only")));

        let mut h = handler_with(p);
        h.handle_key(key(KeyCode::Char('G')));
        assert_eq!(
            h.handle_key(key(KeyCode::Enter)),
            InputAction::TabPickerConfirm {
                conn: ConnId::Local,
                session: "other".to_string(),
                tab_id: Some(4),
                current: "main".to_string(),
                pane: None,
            }
        );
    }

    /// Twelve sessions of one tab each, after the current one: far more rows
    /// than a 12-row screen holds.
    fn overflowing_picker() -> TabPickerOverlay {
        let mut sessions = vec![session(
            "main",
            true,
            vec![tab(1, "src", true, 1), tab(2, "two", false, 1)],
        )];
        for i in 0..12u64 {
            sessions.push(session(
                &format!("s{i:02}"),
                false,
                vec![tab(10 + i, &format!("tab{i:02}"), true, 1)],
            ));
        }
        picker_with_sessions(sessions).0
    }

    fn drawn(p: &TabPickerOverlay, rows: u16) -> Vec<String> {
        let theme = crate::config::theme::Theme::default();
        p.render(60, rows, &theme)
            .into_iter()
            .map(|c| c.text.trim().to_string())
            .collect()
    }

    #[test]
    fn the_selected_row_is_drawn_when_the_list_is_taller_than_the_screen() {
        let mut p = overflowing_picker();
        p.navigate(crate::client::sidebar::nav::NavKey::Last);
        assert_eq!(p.target(), Some(key_of("s11", Some(21))));
        let rows = drawn(&p, 12);
        assert!(
            rows.iter().any(|r| r == "1: tab11"),
            "the highlighted last row is on screen: {rows:?}"
        );
        assert!(
            rows.iter().any(|r| r.contains(" s11 ")),
            "and so is its session's header: {rows:?}"
        );
        assert!(
            !rows.iter().any(|r| r.contains(" main ")),
            "the window scrolled: the first header is off screen: {rows:?}"
        );
    }

    #[test]
    fn going_back_to_the_top_draws_the_first_row_again() {
        let mut p = overflowing_picker();
        p.navigate(crate::client::sidebar::nav::NavKey::Last);
        // One fewer than the row count: Up from the first row wraps.
        for _ in 1..p.keys().len() {
            p.navigate(crate::client::sidebar::nav::NavKey::Up);
        }
        assert_eq!(p.target(), Some(key_of("main", None)));
        let rows = drawn(&p, 12);
        assert!(
            rows.iter().any(|r| r.contains(" main ")),
            "the first row, main's header, is on screen: {rows:?}"
        );
        assert!(rows.iter().any(|r| r == "+ new tab"));
    }

    #[test]
    fn every_selected_row_is_drawn_while_walking_the_list() {
        let mut p = overflowing_picker();
        let theme = crate::config::theme::Theme::default();
        for _ in 0..p.keys().len() {
            let selected: Vec<_> = p
                .render(60, 12, &theme)
                .into_iter()
                .filter(|c| c.bg == theme.whichkey_fg && !c.text.trim().is_empty())
                .collect();
            assert_eq!(
                selected.len(),
                1,
                "exactly one highlighted row is drawn at {:?}",
                p.target()
            );
            p.navigate(crate::client::sidebar::nav::NavKey::Down);
        }
    }

    #[test]
    fn prefix_p_t_opens_the_picker() {
        let mut h = InputHandler::with_defaults();
        let ctrl_a = KeyEvent {
            code: KeyCode::Char('a'),
            modifiers: KeyModifiers::CONTROL,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        };
        h.handle_key(ctrl_a);
        h.handle_key(key(KeyCode::Char('p')));
        assert_eq!(
            h.handle_key(key(KeyCode::Char('t'))),
            InputAction::TabPickerOpen
        );
        assert_eq!(h.mode, Mode::Command);
    }
}
