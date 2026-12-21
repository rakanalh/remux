pub mod agents;
pub mod keybindings;
pub mod messaging;
pub mod notifications;
pub mod pane_title;
pub mod sidebar;
pub mod theme;
pub mod watcher;

use serde::{Deserialize, Serialize};

// ---------------------------------------------------------------------------
// Config root
// ---------------------------------------------------------------------------

/// Top-level Remux configuration, loaded from the config file
/// ([`crate::paths::config_file`]).
#[derive(Debug, Deserialize)]
#[serde(default)]
pub struct Config {
    pub general: GeneralConfig,
    pub appearance: AppearanceConfig,
    pub modes: ModesConfig,
    pub keybindings: KeybindingsConfig,
    /// Named remote servers reachable over SSH, keyed by a short label used in
    /// the session manager tree. Configured via `[remotes.<name>]` tables.
    pub remotes: std::collections::HashMap<String, RemoteConfig>,
    /// Sidebar definitions, in declaration order. Empty means no chrome.
    #[serde(default)]
    pub sidebar: Vec<sidebar::SidebarConfig>,
    /// Which commands the agents panel counts as an agent, and what a blocked
    /// one looks like. Read by the SERVER (it owns the PTYs and the screens);
    /// the client only paints what it is told.
    #[serde(default)]
    pub agents: agents::AgentsConfig,
    /// Which automatic layouts `LayoutNext` cycles through. Read by the SERVER,
    /// which owns every tab's and view's layout.
    #[serde(default)]
    pub layouts: crate::server::layout::EnabledLayouts,
    /// Mailbox lifetime and bounds for agent messaging. Read by the SERVER,
    /// which owns every mailbox.
    #[serde(default)]
    pub messaging: messaging::MessagingConfig,
    /// Desktop notifications for agents. Read by the CLIENT, which sends them.
    #[serde(default)]
    pub notifications: notifications::NotificationsConfig,
    /// How `PaneToggleZoom` zooms a pane. Read by the SERVER, which owns every
    /// tab's zoom and sizes the zoomed pane's PTY.
    #[serde(default)]
    pub zoom: ZoomConfig,
    /// Mouse settings that belong to the user's terminal and keyboard. Read by
    /// the CLIENT, which may view several servers.
    #[serde(default)]
    pub mouse: MouseConfig,
}

/// Keep a TOML value of any type as text, so that the reader can warn about
/// it and fall back to a default. A type error here would fail the whole
/// config and drop every other table with it.
pub(crate) fn any_as_text<'de, D: serde::Deserializer<'de>>(
    de: D,
) -> Result<Option<String>, D::Error> {
    Ok(Some(match toml::Value::deserialize(de)? {
        toml::Value::String(text) => text,
        other => other.to_string(),
    }))
}

/// The `[mouse]` section.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct MouseConfig {
    /// The modifier that turns a right press into one for remux, by name. See
    /// [`MouseConfig::menu_modifier`].
    #[serde(deserialize_with = "any_as_text")]
    pub menu_modifier: Option<String>,
}

/// The modifier held with a right press to open the pane menu over an
/// application that tracks the mouse.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuModifier {
    Alt,
    Ctrl,
    None,
}

impl MouseConfig {
    /// `menu_modifier` by name, case-insensitively. An unknown name logs a
    /// warning and falls back to Alt. Shift is not offered because terminals
    /// keep Shift+click for their own selection and never report it.
    pub fn menu_modifier(&self) -> MenuModifier {
        let Some(name) = self.menu_modifier.as_deref() else {
            return MenuModifier::Alt;
        };
        match name.to_ascii_lowercase().as_str() {
            "alt" => MenuModifier::Alt,
            "ctrl" => MenuModifier::Ctrl,
            "none" => MenuModifier::None,
            _ => {
                log::warn!(
                    "config: [mouse] menu_modifier = {name:?} is not one of \"alt\", \"ctrl\" or \"none\"; using \"alt\""
                );
                MenuModifier::Alt
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Remotes
// ---------------------------------------------------------------------------

/// Configuration for a single remote Remux server reachable over SSH.
///
/// Example `config.toml`:
/// ```toml
/// [remotes.pi]
/// ssh = "pi@raspberrypi.local"
/// remux_path = "/usr/local/bin/remux"
/// ```
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct RemoteConfig {
    /// SSH destination, e.g. `"user@host"` (relies on `~/.ssh/config`).
    pub ssh: String,
    /// Optional SSH port (`-p`).
    pub port: Option<u16>,
    /// Optional identity file (`-i`).
    pub identity: Option<String>,
    /// Path to the `remux` binary on the remote host.
    pub remux_path: String,
    /// Extra arguments passed to `ssh` before the destination.
    pub extra_args: Vec<String>,
    /// When true, connect this remote automatically at client startup (instead
    /// of lazily on demand).
    pub auto_connect: bool,
    /// What the SERVER accepts back over a link it dialled to this remote.
    /// The client ignores it.
    pub inbound: Inbound,
}

/// What a server stores from a remote it dialled. Dialling a remote must not
/// let that remote instruct every local agent through their mailboxes.
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Inbound {
    /// Nothing.
    Off,
    /// Only answers to messages a pane here sent over that link.
    #[default]
    Replies,
    /// Anything addressed to a pane here.
    Any,
    /// A spelling this build does not know, reported at startup and read as
    /// `replies`.
    #[serde(other)]
    Unknown,
}

impl RemoteConfig {
    /// The `ssh` argv that runs `remux relay` on this remote, with no stdio
    /// set. `batch` adds `-o BatchMode=yes` first, for a dial nobody can
    /// answer a prompt for: the server's own. `--` ends the options, so a
    /// destination can never read as one.
    pub fn ssh_command(&self, batch: bool) -> tokio::process::Command {
        let mut cmd = tokio::process::Command::new("ssh");
        if batch {
            cmd.arg("-o").arg("BatchMode=yes");
        }
        if let Some(port) = self.port {
            cmd.arg("-p").arg(port.to_string());
        }
        if let Some(identity) = &self.identity {
            cmd.arg("-i").arg(identity);
        }
        cmd.args(&self.extra_args)
            .arg("--")
            .arg(&self.ssh)
            .arg(&self.remux_path)
            .arg("relay");
        cmd
    }
}

impl Default for RemoteConfig {
    fn default() -> Self {
        Self {
            ssh: String::new(),
            port: None,
            identity: None,
            remux_path: "remux".to_string(),
            extra_args: Vec::new(),
            auto_connect: false,
            inbound: Inbound::Replies,
        }
    }
}

// ---------------------------------------------------------------------------
// General
// ---------------------------------------------------------------------------

/// General settings that affect the overall behaviour of Remux.
#[derive(Debug, Deserialize)]
#[serde(default)]
pub struct GeneralConfig {
    /// Override the default login shell (`$SHELL` is used if `None`).
    pub default_shell: Option<String>,
    /// Maximum number of scrollback lines per pane.
    pub scrollback_lines: usize,
    /// When true (default), the server persists session state to disk (after
    /// every structural change and on shutdown). When false, no persistence
    /// happens at all -- sessions are never written to disk and
    /// `automatic_restore` is ignored.
    pub save_sessions: bool,
    /// When true (default), automatically restore persisted sessions live on
    /// startup. When false (and `save_sessions` is true), persisted sessions
    /// are loaded as dormant/resurrectable instead of being brought live, and
    /// can be materialized on demand from the session manager.
    pub automatic_restore: bool,
    /// When true (default), mouse text selection auto-copies to clipboard on
    /// release and clears the selection. When false, the selection stays visible
    /// for keyboard adjustment in Visual mode.
    pub mouse_auto_yank: bool,
    /// When true (default), an application running in a pane may put text on the
    /// user's system clipboard by emitting `OSC 52` — how editors, pagers and
    /// TUI tools copy. Set it false to let nothing but the user's own selections
    /// reach the clipboard. Consulted server-side, so for a remote session it is
    /// the *remote* server's setting that applies. Clipboard *reads* are never
    /// served, whatever this is set to.
    pub allow_app_clipboard: bool,
    /// When true (default), a pane's agent may report the session it is
    /// running, and a restore types the agent's resume command into the pane.
    /// When false, reports are refused and nothing is stored or typed, so no
    /// session id reaches the disk. Server-read: `remux restart` applies it.
    pub resume_agents: bool,
    /// How long a restore waits between typing one pane's resume command and
    /// the next, across every restored session, so several agents do not all
    /// start at once.
    pub resume_agent_delay_ms: u64,
    /// Extra words for a restored resume line, keyed by agent name, placed
    /// after the program and before the session reference, so a flag that takes
    /// a value would swallow that reference. [`Config::parse`] drops an entry
    /// with a word that cannot be typed safely into a shell. Server-read:
    /// `remux restart` applies it.
    pub resume_agent_args: std::collections::HashMap<String, Vec<String>>,
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            default_shell: None,
            scrollback_lines: 10_000,
            save_sessions: true,
            automatic_restore: true,
            mouse_auto_yank: true,
            allow_app_clipboard: true,
            resume_agents: true,
            resume_agent_delay_ms: 100,
            resume_agent_args: std::collections::HashMap::new(),
        }
    }
}

// ---------------------------------------------------------------------------
// Appearance
// ---------------------------------------------------------------------------

/// Visual appearance settings.
#[derive(Debug, Deserialize)]
#[serde(default)]
pub struct AppearanceConfig {
    pub status_bar_position: StatusBarPosition,
    pub border_style: BorderStyle,
    /// How a tab shows the hidden panes of a stack; see [`StackStyle`]. Read
    /// by the SERVER, because the look decides every stacked pane's height and
    /// a pane has one PTY for all its clients: `remux restart` applies it.
    #[serde(deserialize_with = "stack_style")]
    pub stack_style: StackStyle,
    pub default_layout: DefaultLayout,
    pub theme: theme::ThemeConfig,
    /// Placement style for the which-key hint popup.
    pub which_key_position: WhichKeyPosition,
    /// Where the popup terminal sits; see [`PopupPosition`]. Applied by the
    /// client, which hot-reloads it.
    pub popup_position: PopupPosition,
    /// Width of the popup terminal as a percentage of the window (`float`) or
    /// of the content area (`left`, `right`). Ignored by `top` and `bottom`,
    /// which span the window. Clamped to `POPUP_MIN_PCT..=POPUP_MAX_PCT`
    /// (20..=100).
    pub popup_width_pct: u8,
    /// Height of the popup terminal as a percentage of the window rows minus
    /// the status bar row (`float`, `top`, `bottom`). Ignored by `left` and
    /// `right`, which run the full content height. Clamped like
    /// `popup_width_pct`.
    pub popup_height_pct: u8,
    /// The template a pane is named by; see [`pane_title`]. `None` names a
    /// pane by its settled window title, else its foreground command.
    pub pane_title: Option<String>,
}

impl Default for AppearanceConfig {
    fn default() -> Self {
        Self {
            status_bar_position: StatusBarPosition::Bottom,
            border_style: BorderStyle::ZellijStyle,
            stack_style: StackStyle::default(),
            default_layout: DefaultLayout::default(),
            theme: theme::ThemeConfig::default(),
            which_key_position: WhichKeyPosition::default(),
            popup_position: PopupPosition::default(),
            popup_width_pct: 80,
            popup_height_pct: 80,
            pane_title: None,
        }
    }
}

/// How a tab shows the panes of a stack that are not the active one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StackStyle {
    /// A one-row title line each, above and below the active pane's box.
    /// Needs zellij borders and enough height, else the stack uses `Tabs`.
    #[default]
    Rows,
    /// One tab strip on the top border.
    Tabs,
}

/// Read a [`StackStyle`] by name, case-insensitively. A value of any type that
/// is no known name warns once, here, and means the default: a type error
/// would fail the whole config and drop every other table with it.
fn stack_style<'de, D: serde::Deserializer<'de>>(de: D) -> Result<StackStyle, D::Error> {
    let name = any_as_text(de)?.unwrap_or_default();
    Ok(match name.to_ascii_lowercase().as_str() {
        "rows" => StackStyle::Rows,
        "tabs" => StackStyle::Tabs,
        _ => {
            log::warn!(
                "config: [appearance] stack_style = {name:?} is not one of \"rows\" or \"tabs\"; using \"rows\""
            );
            StackStyle::default()
        }
    })
}

/// Where the popup terminal is drawn.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum PopupPosition {
    /// A fully framed box centered on the whole window, over every sidebar.
    #[default]
    Float,
    /// A drawer docked to the left edge of the content area.
    Left,
    /// A drawer docked to the right edge of the content area.
    Right,
    /// A drawer docked to the top of the window, over the sidebars.
    Top,
    /// A drawer docked above the status bar row, over the sidebars.
    Bottom,
}

impl PopupPosition {
    /// The position a `popup_position` value or a `PopupToggle` argument
    /// names, in the config's own spelling.
    pub fn parse(name: &str) -> Option<Self> {
        use serde::de::value::{Error, StrDeserializer};
        Self::deserialize(StrDeserializer::<Error>::new(name)).ok()
    }
}

/// A popup's size in percent, as a `PopupToggle` key gives it. An axis left
/// `None` uses the configured percentage.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq, Hash)]
pub struct PopupSize {
    pub width: Option<u8>,
    pub height: Option<u8>,
}

/// Where a `PopupToggle` key opens the popup, and how big.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, Hash)]
pub struct PopupPlacement {
    pub position: PopupPosition,
    pub size: Option<PopupSize>,
}

impl From<PopupPosition> for PopupPlacement {
    fn from(position: PopupPosition) -> Self {
        PopupPlacement {
            position,
            size: None,
        }
    }
}

impl PopupPlacement {
    /// The placement a `PopupToggle` key's arguments name: `None` for no
    /// arguments, else a position and an optional size in percent.
    ///
    /// A float takes `N` (both axes) or `WxH`. A docked position takes one
    /// number, for the axis it sizes (`left` and `right` the width, `top` and
    /// `bottom` the height), because the other axis is not used and a second
    /// number would be silently ignored. Each number is clamped to the range
    /// of `popup_width_pct` and `popup_height_pct`.
    ///
    /// The error is the end of the sentence "action 'PopupToggle' has ...".
    pub fn from_args(args: &[String]) -> Result<Option<Self>, String> {
        let Some(first) = args.first() else {
            return Ok(None);
        };
        let Some(position) = PopupPosition::parse(first) else {
            return Err(
                if first.split('x').all(|part| parse_percent(part).is_some()) {
                    format!("a size '{first}' that needs a position before it")
                } else {
                    format!(
                    "an invalid position '{first}' (expected float, left, right, top or bottom)"
                )
                },
            );
        };
        let Some(text) = args.get(1) else {
            return Ok(Some(position.into()));
        };
        if let Some(extra) = args.get(2) {
            return Err(format!("an unexpected argument '{extra}' after the size"));
        }
        let invalid = || {
            format!("an invalid size '{text}' (expected a percentage such as 80, or WxH such as 80x60 for a float)")
        };
        let size = match (text.split_once('x'), position) {
            (None, PopupPosition::Float) => {
                let pct = parse_percent(text).ok_or_else(invalid)?;
                PopupSize {
                    width: Some(pct),
                    height: Some(pct),
                }
            }
            (None, docked) => {
                let pct = Some(parse_percent(text).ok_or_else(invalid)?);
                match docked {
                    PopupPosition::Left | PopupPosition::Right => PopupSize {
                        width: pct,
                        height: None,
                    },
                    _ => PopupSize {
                        width: None,
                        height: pct,
                    },
                }
            }
            (Some((w, h)), PopupPosition::Float) => PopupSize {
                width: Some(parse_percent(w).ok_or_else(invalid)?),
                height: Some(parse_percent(h).ok_or_else(invalid)?),
            },
            (Some((w, h)), docked) => {
                // Name the axis in the message only for a well-formed WxH.
                if parse_percent(w).is_none() || parse_percent(h).is_none() {
                    return Err(invalid());
                }
                let axis = match docked {
                    PopupPosition::Left | PopupPosition::Right => "width",
                    _ => "height",
                };
                return Err(format!(
                    "a size '{text}' for '{first}' that takes one number, the {axis}"
                ));
            }
        };
        Ok(Some(PopupPlacement {
            position,
            size: Some(size),
        }))
    }
}

/// A percentage of digits only, clamped to the popup range. A number too big
/// for `u32` is a run of digits and clamps like any other large one.
fn parse_percent(text: &str) -> Option<u8> {
    use crate::server::layout::{POPUP_MAX_PCT, POPUP_MIN_PCT};
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let pct = text.parse::<u32>().unwrap_or(u32::MAX);
    Some(pct.clamp(POPUP_MIN_PCT as u32, POPUP_MAX_PCT as u32) as u8)
}

// ---------------------------------------------------------------------------
// Zoom
// ---------------------------------------------------------------------------

/// How a zoomed pane is shown.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum ZoomMode {
    /// The pane fills the tab's whole area and the rest of the layout is hidden.
    #[default]
    Fullscreen,
    /// The pane is a framed, centred box drawn over a layout that keeps its
    /// shape.
    Float,
}

/// The `[zoom]` section.
#[derive(Debug, Deserialize)]
#[serde(default)]
pub struct ZoomConfig {
    /// What `PaneToggleZoom` does. `PaneToggleZoomFloat` is always a float.
    pub mode: ZoomMode,
    /// Width of a float zoom as a percentage of the area the tab's layout
    /// fills. Clamped to `POPUP_MIN_PCT..=POPUP_MAX_PCT`, like the popup's.
    #[serde(deserialize_with = "clamped_percent")]
    pub width: u8,
    /// Height of a float zoom, as `width` is.
    #[serde(deserialize_with = "clamped_percent")]
    pub height: u8,
}

/// An integer percentage of any size, clamped to the popup's range, so a
/// `width = 500` or `height = 0` is a clamped value and not a config that
/// fails to load.
fn clamped_percent<'de, D>(deserializer: D) -> Result<u8, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use crate::server::layout::{POPUP_MAX_PCT, POPUP_MIN_PCT};
    let pct = i64::deserialize(deserializer)?;
    Ok(pct.clamp(POPUP_MIN_PCT as i64, POPUP_MAX_PCT as i64) as u8)
}

impl Default for ZoomConfig {
    fn default() -> Self {
        Self {
            mode: ZoomMode::default(),
            width: 90,
            height: 90,
        }
    }
}

impl ZoomConfig {
    /// `(width_pct, height_pct)` in the form [`crate::server::layout::popup_rect`]
    /// takes.
    pub fn float_pct(&self) -> (u8, u8) {
        (self.width, self.height)
    }
}

/// Placement style for the which-key hint popup.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum WhichKeyPosition {
    /// A bordered box centered horizontally and anchored to the bottom of the
    /// screen (the historical default).
    #[default]
    Anchored,
    /// The same bordered box, centered both horizontally and vertically.
    Centered,
    /// An emacs/ivy-like panel spanning the full terminal width, anchored to
    /// the bottom above the status bar row.
    FullWidth,
}

/// The layout every new tab starts in; see [`Config::new_tab_layout`] for the
/// `[layouts]` fallback.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum DefaultLayout {
    #[default]
    Bsp,
    Master,
    MasterLeft,
    MasterRight,
    Monocle,
    Grid,
    Columns,
    Rows,
    Custom,
}

impl DefaultLayout {
    /// Convert this config enum to the layout module's `LayoutMode`.
    pub fn to_layout_mode(&self) -> crate::server::layout::LayoutMode {
        use crate::server::layout::*;
        match self {
            DefaultLayout::Bsp => LayoutMode::Bsp(BspLayout),
            DefaultLayout::Master => LayoutMode::Master(MasterLayout::default()),
            DefaultLayout::MasterLeft => LayoutMode::Master(MasterLayout::at(MasterPosition::Left)),
            DefaultLayout::MasterRight => {
                LayoutMode::Master(MasterLayout::at(MasterPosition::Right))
            }
            DefaultLayout::Monocle => LayoutMode::Monocle(MonocleLayout),
            DefaultLayout::Grid => LayoutMode::Grid(GridLayout),
            DefaultLayout::Columns => LayoutMode::Columns(ColumnsLayout),
            DefaultLayout::Rows => LayoutMode::Rows(RowsLayout),
            DefaultLayout::Custom => LayoutMode::Custom(CustomLayout),
        }
    }
}

/// Border rendering style for pane frames.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BorderStyle {
    ZellijStyle,
    TmuxStyle,
}

/// Where the status bar is placed.
#[derive(Debug, Deserialize, Clone, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum StatusBarPosition {
    Top,
    Bottom,
}

// ---------------------------------------------------------------------------
// Modes
// ---------------------------------------------------------------------------

/// Per-mode configuration.
#[derive(Debug, Deserialize)]
#[serde(default)]
pub struct ModesConfig {
    pub command: CommandModeConfig,
}

#[allow(clippy::derivable_impls)]
impl Default for ModesConfig {
    fn default() -> Self {
        Self {
            command: CommandModeConfig::default(),
        }
    }
}

/// Configuration specific to Command mode.
#[derive(Debug, Deserialize)]
#[serde(default)]
pub struct CommandModeConfig {
    /// Timeout in milliseconds before the which-key popup appears.
    pub timeout_ms: u64,
}

impl Default for CommandModeConfig {
    fn default() -> Self {
        Self { timeout_ms: 500 }
    }
}

// ---------------------------------------------------------------------------
// Keybindings
// ---------------------------------------------------------------------------

/// Per-mode keybinding configuration.
///
/// Example `config.toml`:
/// ```toml
/// [keybindings.command]
/// leader = "Ctrl-a"
///
/// [keybindings.command.t]
/// _label = "Tab"
/// n = "TabNew; EnterNormal"
/// c = "TabClose; EnterNormal"
/// r = "TabRename"
/// ```
#[derive(Debug, Deserialize)]
#[serde(default)]
pub struct KeybindingsConfig {
    /// Command mode keybinding overrides (tree-based).
    pub command: toml::Value,
    /// Visual mode keybinding overrides (tree-based).
    pub visual: toml::Value,
    /// Deprecated: `[keybindings.normal]` is accepted as an alias for `command`.
    pub normal: toml::Value,
    /// Session-manager chord overrides (`chord = "ActionName"`). Absent = the
    /// built-in defaults; user entries override/extend them.
    pub session_manager: toml::Value,
}

impl Default for KeybindingsConfig {
    fn default() -> Self {
        Self {
            command: toml::Value::Table(toml::map::Map::new()),
            visual: toml::Value::Table(toml::map::Map::new()),
            normal: toml::Value::Table(toml::map::Map::new()),
            session_manager: toml::Value::Table(toml::map::Map::new()),
        }
    }
}

// ---------------------------------------------------------------------------
// Default for the root Config
// ---------------------------------------------------------------------------

#[allow(clippy::derivable_impls)]
impl Default for Config {
    fn default() -> Self {
        Self {
            general: GeneralConfig::default(),
            appearance: AppearanceConfig::default(),
            modes: ModesConfig::default(),
            keybindings: KeybindingsConfig::default(),
            remotes: std::collections::HashMap::new(),
            sidebar: Vec::new(),
            agents: agents::AgentsConfig::default(),
            layouts: crate::server::layout::EnabledLayouts::default(),
            messaging: messaging::MessagingConfig::default(),
            notifications: notifications::NotificationsConfig::default(),
            zoom: ZoomConfig::default(),
            mouse: MouseConfig::default(),
        }
    }
}

// ---------------------------------------------------------------------------
// Config loading
// ---------------------------------------------------------------------------

impl Config {
    /// Load the configuration from the config file ([`crate::paths::config_file`]).
    ///
    /// If the file does not exist, returns the default configuration.
    /// If the file exists but contains invalid TOML, returns an error.
    pub fn load() -> anyhow::Result<Self> {
        let config_path = match crate::paths::config_file() {
            Some(path) => path,
            None => return Ok(Self::default()),
        };

        if !config_path.exists() {
            return Ok(Self::default());
        }

        let contents = std::fs::read_to_string(&config_path)?;
        Self::parse(&contents)
    }

    /// A config file's contents as [`Self::load`] reads them, each problem
    /// logged.
    pub fn parse(contents: &str) -> anyhow::Result<Self> {
        let mut config: Config = toml::from_str(contents)?;
        for problem in config.check_remotes() {
            log::warn!("{problem}");
        }
        for problem in config.check_resume_agent_args() {
            log::warn!("{problem}");
        }
        config.warn_unknown_pane_title_placeholders();
        for problem in config.messaging.problems() {
            log::warn!("{problem}");
        }
        for problem in config.submit_rows_without_an_agent() {
            log::warn!("{problem}");
        }
        if config.layouts.none_enabled() {
            log::warn!("[layouts]: every layout is disabled; cycling through all of them");
        }
        let default = config.appearance.default_layout.to_layout_mode();
        if !config.layouts.allows(&default) {
            log::warn!(
                "[appearance] default_layout = {:?} is disabled under [layouts]; new tabs start in {}",
                default.name(),
                config.new_tab_layout().name()
            );
        }
        Ok(config)
    }

    /// Drop every `[general.resume_agent_args]` entry with a word that cannot
    /// be typed safely, so that agent resumes without its extra words and keeps
    /// its session record. One line per dropped entry and per key that names no
    /// agent. A line never holds a word: the words are the user's text.
    fn check_resume_agent_args(&mut self) -> Vec<String> {
        let mut problems = Vec::new();
        self.general.resume_agent_args.retain(|agent, words| {
            if !crate::server::agent_session::is_known_agent(agent) {
                problems.push(format!(
                    "[general.resume_agent_args] {agent:?} names no agent, so it is never used"
                ));
            }
            let typable = words
                .iter()
                .all(|word| crate::server::agent_session::typable(word));
            if !typable {
                problems.push(format!(
                    "[general.resume_agent_args] {agent:?} dropped: a word holds a backslash or \
                     a control character, so that agent resumes without its extra words"
                ));
            }
            typable
        });
        problems.sort();
        problems
    }

    /// One line per `[messaging.submit.<command>]` row whose command is not in
    /// `[agents] commands`: no pane is ever that agent, so the row is never
    /// used, which is usually a misspelling.
    pub fn submit_rows_without_an_agent(&self) -> Vec<String> {
        self.messaging
            .submit
            .keys()
            .filter(|command| !self.agents.commands.contains(command))
            .map(|command| {
                format!(
                    "[messaging.submit.{command}] names no command in [agents] commands, so it is never used"
                )
            })
            .collect()
    }

    /// The layout every new tab starts in: `default_layout`, or the first
    /// enabled layout when `[layouts]` disables it.
    pub fn new_tab_layout(&self) -> crate::server::layout::LayoutMode {
        self.layouts
            .or_first(self.appearance.default_layout.to_layout_mode())
    }

    fn warn_unknown_pane_title_placeholders(&self) {
        let Some(template) = self.appearance.pane_title.as_deref() else {
            return;
        };
        let unknown = pane_title::unknown_placeholders(template);
        if !unknown.is_empty() {
            log::warn!(
                "[appearance] pane_title: unknown placeholder(s) {unknown:?} are shown literally; \
known ones are {:?}",
                pane_title::PLACEHOLDERS
            );
        }
    }

    /// Return the theme for the current configuration.
    pub fn theme(&self) -> theme::Theme {
        theme::Theme::from_config(&self.appearance.theme)
    }

    /// Return the compositor theme for the current configuration.
    pub fn compositor_theme(&self) -> theme::CompositorTheme {
        theme::CompositorTheme::from_config(&self.appearance.theme)
    }

    /// Build the effective keybinding tree by starting from defaults and
    /// merging any user-defined overrides from the config file.
    ///
    /// Supports both `[keybindings.command]` and the deprecated
    /// `[keybindings.normal]` section (with a warning).
    pub fn keybinding_tree(&self) -> keybindings::KeybindingTree {
        let mut tree = keybindings::KeybindingTree::default();

        // Check for deprecated [keybindings.normal] first.
        if let Some(table) = self.keybindings.normal.as_table() {
            if !table.is_empty() {
                if let Some(user_tree) =
                    keybindings::KeybindingTree::from_toml(&self.keybindings.normal)
                {
                    tree.merge(&user_tree);
                }
            }
        }

        // Then merge [keybindings.command] on top (takes priority).
        if let Some(table) = self.keybindings.command.as_table() {
            if !table.is_empty() {
                if let Some(user_tree) =
                    keybindings::KeybindingTree::from_toml(&self.keybindings.command)
                {
                    tree.merge(&user_tree);
                }
            }
        }

        tree
    }

    /// Build the effective shortcut bindings by starting from defaults
    /// and merging any user-defined overrides from `[keybindings.command]`.
    pub fn shortcut_bindings(&self) -> keybindings::ShortcutBindings {
        let mut bindings = keybindings::ShortcutBindings::default();
        if let Some(table) = self.keybindings.command.as_table() {
            if !table.is_empty() {
                if let Some(user_bindings) =
                    keybindings::ShortcutBindings::from_toml(&self.keybindings.command)
                {
                    bindings.merge(&user_bindings);
                }
            }
        }
        bindings
    }

    /// Build the effective session-manager chord bindings, starting from the
    /// built-in defaults and applying any `[keybindings.session_manager]`
    /// overrides. When the section is absent this yields the defaults.
    pub fn session_manager_bindings(&self) -> keybindings::SessionManagerBindings {
        keybindings::SessionManagerBindings::from_toml(&self.keybindings.session_manager)
    }

    /// Every keybinding the config holds that is ignored, or deprecated, as a
    /// human-readable message.
    ///
    /// The bindings are built several times per load (here, in
    /// [`Config::binding_problems`] and by each consumer), so building them
    /// logs nothing and [`Config::validate`] logs these once.
    pub fn binding_warnings(&self) -> Vec<String> {
        let mut warnings = Vec::new();
        if self
            .keybindings
            .normal
            .as_table()
            .is_some_and(|t| !t.is_empty())
        {
            warnings.push(
                "[keybindings.normal] is deprecated; use [keybindings.command] instead".to_string(),
            );
        }
        if let Some((_, problems)) = keybindings::ShortcutBindings::parse(&self.keybindings.command)
        {
            warnings.extend(problems);
        }
        warnings
    }

    /// Validate cross-references between config sections.
    /// Logs errors for invalid references and warnings for ignored bindings.
    /// Returns true if valid. Call it once per config load: every warning
    /// it logs is logged again by a second call.
    pub fn validate(&self) -> bool {
        for warning in self.binding_warnings() {
            log::warn!("{warning}");
        }
        let mut valid = true;
        for problem in self.binding_problems() {
            log::error!("{problem}");
            valid = false;
        }

        // Not `&&`: both checks must run so both get logged.
        let tree = self.keybinding_tree();
        let shortcuts = self.shortcut_bindings();
        let groups_valid = shortcuts.validate_group_refs(&tree);
        valid && groups_valid
    }

    /// Every keybinding whose action string does not resolve, as a
    /// human-readable message naming the binding and the offending name.
    ///
    /// Split out from [`Config::validate`] so tests can assert on the messages
    /// directly rather than scraping the log.
    pub fn binding_problems(&self) -> Vec<String> {
        keybindings::unresolved_actions(&self.keybinding_tree(), &self.shortcut_bindings())
    }

    /// Parse the leader key from the config.
    ///
    /// Looks in `[keybindings.command]` for a `leader` key. Falls back to
    /// `[keybindings.normal]` for backward compatibility. Defaults to Ctrl-a.
    pub fn leader_key(&self) -> crossterm::event::KeyEvent {
        // Check [keybindings.command] first.
        if let Some(table) = self.keybindings.command.as_table() {
            if table.contains_key("leader") {
                return keybindings::parse_leader_key(table);
            }
        }
        // Fall back to deprecated [keybindings.normal].
        if let Some(table) = self.keybindings.normal.as_table() {
            if table.contains_key("leader") {
                return keybindings::parse_leader_key(table);
            }
        }
        keybindings::default_leader_key()
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

impl Config {
    /// Report every `[remotes.<key>]` whose key could not be a host, and an
    /// `inbound` this build does not know, which reads as `replies`. Such a
    /// remote is KEPT: the client connects to it like any other, and only
    /// messaging refuses it, since a remote named `user` would label its mail
    /// `From: user:%1`. It is named here rather than left to fail on first use.
    pub fn check_remotes(&mut self) -> Vec<String> {
        let mut out = Vec::new();
        for (key, remote) in &mut self.remotes {
            if !crate::protocol::valid_host(key) {
                out.push(format!(
                    "[remotes.{key}] is not a valid host name for messaging (a reserved word, or a leading - or .): it can be connected to, but not sent to"
                ));
            }
            if remote.inbound == Inbound::Unknown {
                out.push(format!(
                    "[remotes.{key}] inbound is not \"off\", \"replies\" or \"any\"; using \"replies\""
                ));
                remote.inbound = Inbound::Replies;
            }
        }
        out.sort();
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::keybindings::tree_path;

    #[test]
    fn default_config_values() {
        let config = Config::default();
        assert_eq!(config.general.scrollback_lines, 10_000);
        assert!(config.general.automatic_restore);
        assert!(config.general.save_sessions);
        assert_eq!(config.modes.command.timeout_ms, 500);
        assert_eq!(
            config.appearance.status_bar_position,
            StatusBarPosition::Bottom
        );
        assert!(config.general.default_shell.is_none());
    }

    #[test]
    fn agent_resume_defaults_and_every_key_parses() {
        let config = Config::default();
        assert!(config.general.resume_agents);
        assert_eq!(config.general.resume_agent_delay_ms, 100);
        assert!(config.general.resume_agent_args.is_empty());
        let config: Config = toml::from_str(
            r#"
            [general]
            resume_agents = false
            resume_agent_delay_ms = 1500

            [general.resume_agent_args]
            claude = ["--dangerously-skip-permissions"]
            not-an-agent = ["--whatever"]
        "#,
        )
        .unwrap();
        assert!(!config.general.resume_agents);
        assert_eq!(config.general.resume_agent_delay_ms, 1500);
        assert_eq!(
            config.general.resume_agent_args["claude"],
            ["--dangerously-skip-permissions"]
        );
    }

    #[test]
    fn a_resume_agent_args_entry_with_an_untypable_word_is_dropped() {
        for bad in [
            r#""a\u0003b""#,
            r#""a\rb""#,
            r#""a\nb""#,
            r#""a\\b""#,
            "'x\\'",
        ] {
            let mut config: Config = toml::from_str(&format!(
                "[general.resume_agent_args]\n\
                 claude = [\"--fine\", {bad}]\n\
                 codex = [\"--yolo\"]\n"
            ))
            .unwrap();
            let problems = config.check_resume_agent_args();
            assert_eq!(problems.len(), 1, "{bad}: {problems:?}");
            assert!(problems[0].contains("\"claude\""), "{problems:?}");
            assert!(!problems[0].contains("--fine"), "{problems:?}");
            assert!(
                !config.general.resume_agent_args.contains_key("claude"),
                "{bad}"
            );
            assert_eq!(config.general.resume_agent_args["codex"], ["--yolo"]);
        }
    }

    #[test]
    fn config_parse_applies_the_resume_agent_args_check() {
        let config =
            Config::parse("[general.resume_agent_args]\nclaude = [\"a\\u0003b\"]\n").unwrap();
        assert!(config.general.resume_agent_args.is_empty());
    }

    #[test]
    fn an_unknown_resume_agent_args_key_is_warned_about_and_kept() {
        let mut config: Config =
            toml::from_str("[general.resume_agent_args]\ncluade = [\"--x\"]\nclaude = [\"--y\"]\n")
                .unwrap();
        let problems = config.check_resume_agent_args();
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].contains("\"cluade\""), "{problems:?}");
        assert_eq!(config.general.resume_agent_args.len(), 2);
    }

    #[test]
    fn default_which_key_position_is_anchored() {
        let config = Config::default();
        assert_eq!(
            config.appearance.which_key_position,
            WhichKeyPosition::Anchored
        );
    }

    #[test]
    fn deserialize_which_key_position_full_width() {
        let toml_str = r#"
            [appearance]
            which_key_position = "full_width"
        "#;
        let config: Config = toml::from_str(toml_str).unwrap();
        assert_eq!(
            config.appearance.which_key_position,
            WhichKeyPosition::FullWidth
        );
    }

    #[test]
    fn deserialize_partial_config() {
        let toml_str = r#"
            [general]
            scrollback_lines = 5000
        "#;
        let config: Config = toml::from_str(toml_str).unwrap();
        assert_eq!(config.general.scrollback_lines, 5000);
        // Other values should be defaults.
        assert!(config.general.automatic_restore);
        assert!(config.general.save_sessions);
    }

    #[test]
    fn deserialize_save_sessions_false() {
        let toml_str = r#"
            [general]
            save_sessions = false
        "#;
        let config: Config = toml::from_str(toml_str).unwrap();
        assert!(!config.general.save_sessions);
        // automatic_restore keeps its default when unspecified.
        assert!(config.general.automatic_restore);
    }

    #[test]
    fn deserialize_full_config() {
        let toml_str = r#"
            [general]
            default_shell = "/bin/zsh"
            scrollback_lines = 20000
            automatic_restore = false

            [appearance]
            status_bar_position = "top"

            [modes.command]
            timeout_ms = 300

            [keybindings.command.t]
            _label = "Tab"
            n = "TabNew; EnterNormal"
        "#;
        let config: Config = toml::from_str(toml_str).unwrap();
        assert_eq!(config.general.default_shell, Some("/bin/zsh".to_string()));
        assert_eq!(config.general.scrollback_lines, 20_000);
        assert_eq!(
            config.appearance.status_bar_position,
            StatusBarPosition::Top
        );
        assert_eq!(config.modes.command.timeout_ms, 300);
    }

    #[test]
    fn keybinding_tree_merges_user_overrides() {
        let toml_str = r#"
            [keybindings.command.t]
            _label = "Tab"
            x = "TabExtra"
        "#;
        let config: Config = toml::from_str(toml_str).unwrap();
        let tree = config.keybinding_tree();
        // Default 'n' for tab should still exist.
        assert!(tree.lookup(&tree_path("tn")).is_some());
        // User-added 'x' should also exist.
        assert!(tree.lookup(&tree_path("tx")).is_some());
    }

    #[test]
    fn keybinding_tree_deprecated_normal_still_works() {
        let toml_str = r#"
            [keybindings.normal.t]
            _label = "Tab"
            x = "TabExtra"
        "#;
        let config: Config = toml::from_str(toml_str).unwrap();
        let tree = config.keybinding_tree();
        // User-added 'x' via deprecated [keybindings.normal] should work.
        assert!(tree.lookup(&tree_path("tx")).is_some());
    }

    #[test]
    fn keybinding_tree_default_when_no_overrides() {
        let config = Config::default();
        let tree = config.keybinding_tree();
        assert!(tree.lookup(&tree_path("tn")).is_some());
    }

    #[test]
    fn default_border_style_settings() {
        let config = Config::default();
        assert_eq!(config.appearance.border_style, BorderStyle::ZellijStyle);
    }

    #[test]
    fn deserialize_border_style_zellij_style() {
        let toml_str = r#"
            [appearance]
            border_style = "zellij_style"
        "#;
        let config: Config = toml::from_str(toml_str).unwrap();
        assert_eq!(config.appearance.border_style, BorderStyle::ZellijStyle);
    }

    #[test]
    fn deserialize_border_style_tmux_style() {
        let toml_str = r#"
            [appearance]
            border_style = "tmux_style"
        "#;
        let config: Config = toml::from_str(toml_str).unwrap();
        assert_eq!(config.appearance.border_style, BorderStyle::TmuxStyle);
    }

    #[test]
    fn default_appearance_has_zellij_style() {
        let appearance = AppearanceConfig::default();
        assert_eq!(appearance.border_style, BorderStyle::ZellijStyle);
        let AppearanceConfig {
            status_bar_position: _,
            border_style,
            stack_style: _,
            default_layout: _,
            theme: _,
            which_key_position: _,
            popup_position: _,
            popup_width_pct: _,
            popup_height_pct: _,
            pane_title: _,
        } = &appearance;
        assert_eq!(*border_style, BorderStyle::ZellijStyle);
    }

    #[test]
    fn zoom_defaults_to_a_fullscreen_zoom_with_a_90_by_90_float() {
        let zoom = Config::default().zoom;
        assert_eq!(zoom.mode, ZoomMode::Fullscreen);
        assert_eq!(zoom.float_pct(), (90, 90));
    }

    #[test]
    fn zoom_section_parses_mode_and_size() {
        let config: Config =
            toml::from_str("[zoom]\nmode = \"float\"\nwidth = 70\nheight = 60\n").unwrap();
        assert_eq!(config.zoom.mode, ZoomMode::Float);
        assert_eq!(config.zoom.float_pct(), (70, 60));
    }

    #[test]
    fn zoom_section_keeps_the_defaults_it_does_not_name() {
        let config: Config = toml::from_str("[zoom]\nmode = \"float\"\n").unwrap();
        assert_eq!(config.zoom.float_pct(), (90, 90));
        let config: Config = toml::from_str("[zoom]\nwidth = 50\n").unwrap();
        assert_eq!(config.zoom.mode, ZoomMode::Fullscreen);
        assert_eq!(config.zoom.float_pct(), (50, 90));
    }

    #[test]
    fn zoom_size_clamps_instead_of_failing_the_config() {
        for (given, want) in [
            (0, 20),
            (19, 20),
            (20, 20),
            (100, 100),
            (101, 100),
            (500, 100),
            (-5, 20),
        ] {
            let config: Config =
                toml::from_str(&format!("[zoom]\nwidth = {given}\nheight = {given}\n"))
                    .unwrap_or_else(|e| panic!("{given}: {e}"));
            assert_eq!(config.zoom.float_pct(), (want, want), "{given}");
        }
        assert!(toml::from_str::<Config>("[zoom]\nwidth = \"wide\"\n").is_err());
    }

    #[test]
    fn menu_modifier_reads_each_name_and_falls_back_to_alt() {
        for (value, want) in [
            (Some("\"alt\""), MenuModifier::Alt),
            (Some("\"ctrl\""), MenuModifier::Ctrl),
            (Some("\"none\""), MenuModifier::None),
            (Some("\"ALT\""), MenuModifier::Alt),
            (Some("\"Ctrl\""), MenuModifier::Ctrl),
            (None, MenuModifier::Alt),
            (Some("\"shift\""), MenuModifier::Alt),
            (Some("\"x\""), MenuModifier::Alt),
            (Some("3"), MenuModifier::Alt),
            (Some("true"), MenuModifier::Alt),
        ] {
            let mouse = value.map_or(String::new(), |v| format!("[mouse]\nmenu_modifier = {v}\n"));
            let text = format!(
                "[appearance]\nborder_style = \"tmux_style\"\n\n{mouse}\n[[sidebar]]\nedge = \"left\"\nsize = 30\n\n[[sidebar.panel]]\nplugin = \"placeholder\"\n"
            );
            let config = Config::parse(&text).unwrap_or_else(|e| panic!("{value:?}: {e}"));
            assert_eq!(config.mouse.menu_modifier(), want, "{value:?}");
            assert_eq!(
                config.sidebar.len(),
                1,
                "{value:?}: the sidebar still loads"
            );
            assert_eq!(
                config.appearance.border_style,
                BorderStyle::TmuxStyle,
                "{value:?}: the other tables still load"
            );
        }
    }

    #[test]
    fn stack_style_reads_each_name_and_falls_back_to_rows() {
        for (value, want) in [
            (None, StackStyle::Rows),
            (Some("\"rows\""), StackStyle::Rows),
            (Some("\"tabs\""), StackStyle::Tabs),
            (Some("\"Tabs\""), StackStyle::Tabs),
            (Some("\"foo\""), StackStyle::Rows),
            (Some("7"), StackStyle::Rows),
        ] {
            let line = value.map_or(String::new(), |v| format!("stack_style = {v}\n"));
            let text = format!(
                "[appearance]\nborder_style = \"tmux_style\"\n{line}\n[zoom]\nmode = \"float\"\n"
            );
            let config = Config::parse(&text).unwrap_or_else(|e| panic!("{value:?}: {e}"));
            assert_eq!(config.appearance.stack_style, want, "{value:?}");
            assert_eq!(config.appearance.border_style, BorderStyle::TmuxStyle);
            assert_eq!(config.zoom.mode, ZoomMode::Float, "{value:?}");
        }
    }

    #[test]
    fn the_sample_configs_stack_style_line_parses_uncommented() {
        let sample = include_str!("../../config.sample.toml");
        let line = sample
            .lines()
            .find_map(|l| l.strip_prefix("# stack_style = "))
            .expect("config.sample.toml has a stack_style line");
        assert_eq!(line, "\"rows\"", "the sample names the default");
        let config = Config::parse(&format!("[appearance]\nstack_style = {line}\n")).unwrap();
        assert_eq!(config.appearance.stack_style, StackStyle::Rows);
    }

    #[test]
    fn zoom_mode_rejects_an_unknown_spelling() {
        assert!(toml::from_str::<Config>("[zoom]\nmode = \"Float\"\n").is_err());
    }

    #[test]
    fn popup_position_defaults_to_float() {
        assert_eq!(
            Config::default().appearance.popup_position,
            PopupPosition::Float
        );
    }

    #[test]
    fn popup_position_parses_every_value() {
        for (value, want) in [
            ("float", PopupPosition::Float),
            ("left", PopupPosition::Left),
            ("right", PopupPosition::Right),
            ("top", PopupPosition::Top),
            ("bottom", PopupPosition::Bottom),
        ] {
            let config: Config =
                toml::from_str(&format!("[appearance]\npopup_position = \"{value}\"\n")).unwrap();
            assert_eq!(config.appearance.popup_position, want, "{value}");
        }
    }

    #[test]
    fn popup_position_parse_agrees_with_the_config_spelling() {
        use PopupPosition::*;
        for position in [Float, Left, Right, Top, Bottom] {
            let json = serde_json::to_string(&position).unwrap();
            let name = json.trim_matches('"');
            assert_eq!(PopupPosition::parse(name), Some(position), "{name}");
        }
        assert_eq!(PopupPosition::parse("sideways"), None);
        assert_eq!(
            PopupPosition::parse("Float"),
            None,
            "the spelling is snake_case"
        );
    }

    fn args(text: &str) -> Vec<String> {
        text.split_whitespace().map(str::to_string).collect()
    }

    fn placement(position: PopupPosition, width: Option<u8>, height: Option<u8>) -> PopupPlacement {
        PopupPlacement {
            position,
            size: Some(PopupSize { width, height }),
        }
    }

    #[test]
    fn popup_toggle_args_name_a_position_and_an_optional_size() {
        use PopupPosition::*;
        let ok = |text: &str| PopupPlacement::from_args(&args(text));
        assert_eq!(ok(""), Ok(None));
        assert_eq!(ok("right"), Ok(Some(Right.into())));
        assert_eq!(
            ok("float 80"),
            Ok(Some(placement(Float, Some(80), Some(80))))
        );
        assert_eq!(
            ok("float 80x60"),
            Ok(Some(placement(Float, Some(80), Some(60))))
        );
        assert_eq!(ok("right 40"), Ok(Some(placement(Right, Some(40), None))));
        assert_eq!(ok("left 40"), Ok(Some(placement(Left, Some(40), None))));
        assert_eq!(ok("bottom 30"), Ok(Some(placement(Bottom, None, Some(30)))));
        assert_eq!(ok("top 30"), Ok(Some(placement(Top, None, Some(30)))));
    }

    #[test]
    fn a_popup_size_is_clamped_to_the_config_range() {
        use PopupPosition::*;
        let ok = |text: &str| PopupPlacement::from_args(&args(text));
        assert_eq!(
            ok("float 5"),
            Ok(Some(placement(Float, Some(20), Some(20))))
        );
        assert_eq!(
            ok("float 0"),
            Ok(Some(placement(Float, Some(20), Some(20))))
        );
        assert_eq!(
            ok("float 250x10"),
            Ok(Some(placement(Float, Some(100), Some(20))))
        );
        assert_eq!(
            ok("right 1000"),
            Ok(Some(placement(Right, Some(100), None)))
        );
        assert_eq!(
            ok("float 99999999999"),
            Ok(Some(placement(Float, Some(100), Some(100)))),
            "a number too big for a machine word still clamps"
        );
    }

    #[test]
    fn a_bad_popup_toggle_argument_is_a_named_error() {
        let err = |text: &str| PopupPlacement::from_args(&args(text)).unwrap_err();
        for (text, want) in [
            ("sideways", "invalid position 'sideways'"),
            ("80", "size '80' that needs a position before it"),
            ("80x60", "size '80x60' that needs a position before it"),
            ("float wide", "invalid size 'wide'"),
            ("float 80x", "invalid size '80x'"),
            ("float x60", "invalid size 'x60'"),
            ("float 80x60x40", "invalid size '80x60x40'"),
            ("float -5", "invalid size '-5'"),
            ("float 8.5", "invalid size '8.5'"),
            ("float 80%", "invalid size '80%'"),
            (
                "right 80x60",
                "size '80x60' for 'right' that takes one number, the width",
            ),
            (
                "bottom 80x60",
                "size '80x60' for 'bottom' that takes one number, the height",
            ),
            ("float 80 60", "unexpected argument '60'"),
        ] {
            let message = err(text);
            assert!(message.contains(want), "{text:?}: {message}");
        }
    }

    #[test]
    fn popup_position_rejects_an_unknown_value() {
        let err = toml::from_str::<Config>("[appearance]\npopup_position = \"middle\"\n");
        assert!(err.is_err());
    }

    #[test]
    fn pane_title_is_unset_by_default_and_read_from_appearance() {
        assert_eq!(Config::default().appearance.pane_title, None);
        let config: Config = toml::from_str(
            r#"
            [appearance]
            pane_title = "{command}: {title}"
        "#,
        )
        .unwrap();
        assert_eq!(
            config.appearance.pane_title.as_deref(),
            Some("{command}: {title}")
        );
    }

    #[test]
    fn default_layout_parses_every_value_to_its_layout_mode() {
        for value in [
            "bsp",
            "master",
            "master_left",
            "master_right",
            "monocle",
            "grid",
            "columns",
            "rows",
            "custom",
        ] {
            let config: Config =
                toml::from_str(&format!("[appearance]\ndefault_layout = \"{value}\"\n")).unwrap();
            assert_eq!(
                config.appearance.default_layout.to_layout_mode().name(),
                value
            );
        }
    }

    #[test]
    fn new_tab_layout_falls_back_when_the_default_is_disabled() {
        let config: Config = toml::from_str(
            r#"
            [appearance]
            default_layout = "grid"
            [layouts]
            bsp = false
            grid = false
        "#,
        )
        .unwrap();
        assert_eq!(config.new_tab_layout().name(), "master");
        assert_eq!(Config::default().new_tab_layout().name(), "bsp");
        let columns: Config =
            toml::from_str("[appearance]\ndefault_layout = \"columns\"\n").unwrap();
        assert_eq!(columns.new_tab_layout().name(), "columns");
    }

    #[test]
    fn layouts_are_all_enabled_without_a_section() {
        let config: Config = toml::from_str("").unwrap();
        assert_eq!(
            config.layouts,
            crate::server::layout::EnabledLayouts::default()
        );
        let d = &config.layouts;
        assert!(d.bsp && d.master && d.master_left && d.master_right);
        assert!(d.monocle && d.grid && d.columns && d.rows);
    }

    #[test]
    fn layouts_missing_keys_stay_enabled() {
        let config: Config = toml::from_str(
            r#"
            [layouts]
            master = false
            master_right = false
            grid = false
        "#,
        )
        .unwrap();
        let l = &config.layouts;
        assert!(!l.master && !l.master_right && !l.grid);
        assert!(l.bsp && l.master_left && l.monocle && l.columns && l.rows);
    }

    #[test]
    fn load_returns_default_when_no_file() {
        let config = Config::load().unwrap();
        assert_eq!(config.general.scrollback_lines, 10_000);
    }

    #[test]
    fn leader_key_default() {
        let config = Config::default();
        let leader = config.leader_key();
        assert_eq!(leader.code, crossterm::event::KeyCode::Char('a'));
        assert_eq!(leader.modifiers, crossterm::event::KeyModifiers::CONTROL);
    }

    #[test]
    fn deserialize_remotes_config() {
        let toml_str = r#"
            [remotes.pi]
            ssh = "pi@raspberrypi.local"
            remux_path = "/usr/local/bin/remux"

            [remotes.server]
            ssh = "user@example.com"
            port = 2222
            identity = "~/.ssh/id_ed25519"
            extra_args = ["-o", "StrictHostKeyChecking=no"]
        "#;
        let config: Config = toml::from_str(toml_str).unwrap();
        assert_eq!(config.remotes.len(), 2);

        let pi = &config.remotes["pi"];
        assert_eq!(pi.ssh, "pi@raspberrypi.local");
        assert_eq!(pi.remux_path, "/usr/local/bin/remux");
        assert!(pi.port.is_none());
        assert!(pi.extra_args.is_empty());

        let server = &config.remotes["server"];
        assert_eq!(server.port, Some(2222));
        assert_eq!(server.identity.as_deref(), Some("~/.ssh/id_ed25519"));
        // remux_path defaults to "remux" when omitted.
        assert_eq!(server.remux_path, "remux");
        assert_eq!(server.extra_args, vec!["-o", "StrictHostKeyChecking=no"]);
    }

    #[test]
    fn ssh_command_prepends_batch_mode_puts_dashdash_before_the_destination_and_matches_connect_ssh(
    ) {
        let remote = RemoteConfig {
            ssh: "user@host".into(),
            port: Some(2222),
            identity: Some("~/.ssh/k".into()),
            remux_path: "/opt/remux".into(),
            extra_args: vec!["-o".into(), "Foo=bar".into()],
            ..RemoteConfig::default()
        };
        let argv = |cmd: tokio::process::Command| -> Vec<String> {
            cmd.as_std()
                .get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect()
        };
        let client = argv(remote.ssh_command(false));
        assert_eq!(
            client,
            [
                "-p",
                "2222",
                "-i",
                "~/.ssh/k",
                "-o",
                "Foo=bar",
                "--",
                "user@host",
                "/opt/remux",
                "relay"
            ]
        );
        let server = argv(remote.ssh_command(true));
        assert_eq!(server[..2], ["-o", "BatchMode=yes"]);
        assert_eq!(
            server[2..],
            client[..],
            "the server's argv is the client's after BatchMode"
        );
        assert_eq!(remote.ssh_command(true).as_std().get_program(), "ssh");
    }

    #[test]
    fn inbound_defaults_to_replies() {
        let config: Config = toml::from_str("[remotes.pi]\nssh = \"pi\"").unwrap();
        assert_eq!(config.remotes["pi"].inbound, Inbound::Replies);
        let mut odd: Config =
            toml::from_str("[remotes.pi]\nssh = \"pi\"\ninbound = \"all\"").unwrap();
        assert_eq!(odd.remotes["pi"].inbound, Inbound::Unknown);
        assert_eq!(odd.check_remotes().len(), 1);
        assert_eq!(odd.remotes["pi"].inbound, Inbound::Replies);
    }

    #[test]
    fn a_loaded_config_keeps_a_remote_whose_name_messaging_refuses() {
        let config = Config::parse("[remotes.claude-box]\nssh = \"c\"").unwrap();
        assert_eq!(config.remotes["claude-box"].ssh, "c");
    }

    #[test]
    fn a_remote_named_like_a_reserved_word_is_reported_by_name_and_kept() {
        let mut config: Config = toml::from_str(
            "[remotes.claude-box]\nssh = \"c\"\n[remotes.user-dev]\nssh = \"r\"\n[remotes.mini]\nssh = \"m\"",
        )
        .unwrap();
        let problems = config.check_remotes();
        assert!(
            problems.iter().any(|p| p.contains("[remotes.claude-box]"))
                && problems.iter().any(|p| p.contains("[remotes.user-dev]")),
            "{problems:?}"
        );
        for key in ["claude-box", "user-dev", "mini"] {
            assert!(config.remotes.contains_key(key), "{key} was dropped");
        }
    }

    #[test]
    fn default_config_has_no_remotes() {
        let config = Config::default();
        assert!(config.remotes.is_empty());
    }

    #[test]
    fn leader_key_from_command_section() {
        let toml_str = r#"
            [keybindings.command]
            leader = "Ctrl-b"
        "#;
        let config: Config = toml::from_str(toml_str).unwrap();
        let leader = config.leader_key();
        assert_eq!(leader.code, crossterm::event::KeyCode::Char('b'));
        assert_eq!(leader.modifiers, crossterm::event::KeyModifiers::CONTROL);
    }

    // -- Binding validation at config load ------------------------------------

    /// `[keybindings.command]` is the root of the which-key tree AND the table
    /// of modifier shortcuts. Keys the tree or the leader reads are not
    /// shortcut problems; only a key no reader takes is reported, once.
    #[test]
    fn a_bare_command_key_is_not_a_shortcut_problem() {
        let config = Config::parse(
            r#"
            [keybindings.command]
            leader = "Ctrl-a"
            _label = "root"
            y = "TabNew; EnterNormal"
            Left = "PaneFocusLeft; EnterNormal"
            "Alt-y" = "Redraw"
            "Shift-Left" = "Redraw"

            [keybindings.command.t]
            _label = "Tab"
            n = "TabNew; EnterNormal"
        "#,
        )
        .unwrap();
        assert_eq!(config.binding_warnings(), Vec::<String>::new());
        let tree = config.keybinding_tree();
        assert!(tree.root.contains_key(&keybindings::TreeKey::Char('y')));
        let alt_y = crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char('y'),
            crossterm::event::KeyModifiers::ALT,
        );
        assert!(config.shortcut_bindings().lookup(&alt_y).is_some());
        let shift_left = crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Left,
            crossterm::event::KeyModifiers::SHIFT,
        );
        assert!(config.shortcut_bindings().lookup(&shift_left).is_some());
    }

    #[test]
    fn a_key_no_reader_takes_is_reported_once() {
        let config = Config::parse(
            r#"
            [keybindings.normal]
            w = "Redraw"

            [keybindings.command]
            y = "TabNew; EnterNormal"
            "Shift-a" = "Redraw"
            "Alt-nope" = "Redraw"

            [keybindings.command."Alt-x"]
            n = "Redraw"
        "#,
        )
        .unwrap();
        let mut warnings = config.binding_warnings();
        warnings.sort();
        assert_eq!(
            warnings,
            vec![
                "[keybindings.normal] is deprecated; use [keybindings.command] instead",
                "shortcut binding 'Alt-nope': unrecognised key notation, skipping",
                "shortcut binding 'Alt-x': nested tables are not supported, skipping",
                "shortcut binding 'Shift-a': modifier required (Alt, Ctrl, etc.), skipping",
            ]
        );
    }

    /// The shipped defaults are clean: loading a config with no keybinding
    /// overrides reports nothing and validates.
    #[test]
    fn valid_config_loads_silently() {
        let config = Config::default();
        assert!(config.binding_problems().is_empty());
        assert!(config.validate());

        // A config that overrides bindings with REAL action names is equally
        // silent -- including the client-only ones.
        let toml_str = r#"
            [keybindings.command]
            "Alt-y" = "PaneFocusRight"

            [keybindings.command.w]
            n = "ViewNew"
            g = "TabNew; EnterNormal"
        "#;
        let config: Config = toml::from_str(toml_str).unwrap();
        assert!(
            config.binding_problems().is_empty(),
            "{:#?}",
            config.binding_problems()
        );
        assert!(config.validate());
    }

    /// A typo'd binding is reported at config load, naming the binding and the
    /// bad action -- instead of silently doing nothing when the key is pressed.
    #[test]
    fn typo_in_binding_is_reported_at_load() {
        let toml_str = r#"
            [keybindings.command]
            "Alt-y" = "PaneFocusRigth"

            [keybindings.command.w]
            n = "ViewNwe"
        "#;
        let config: Config = toml::from_str(toml_str).unwrap();

        let problems = config.binding_problems();
        assert_eq!(problems.len(), 2, "{problems:#?}");
        assert!(
            problems
                .iter()
                .any(|p| p.contains("binding 'w n'") && p.contains("unknown action 'ViewNwe'")),
            "{problems:#?}"
        );
        assert!(
            problems
                .iter()
                .any(|p| p.contains("shortcut 'Alt-y'")
                    && p.contains("unknown action 'PaneFocusRigth'")),
            "{problems:#?}"
        );
        // `validate` logs each problem and reports the config as invalid.
        assert!(!config.validate());
    }

    #[test]
    fn cmd_keys_from_the_config_file_bind_and_unbind() {
        let config: Config = toml::from_str(
            r#"
            [keybindings.command]
            "Super-k" = ""
            "Cmd-j" = "PaneClear"
            "#,
        )
        .unwrap();
        let shortcuts = config.shortcut_bindings();
        let key = |c| {
            crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Char(c),
                crossterm::event::KeyModifiers::SUPER,
            )
        };
        assert!(
            shortcuts.lookup(&key('k')).is_none(),
            "Super-k unbinds Cmd-k"
        );
        assert!(shortcuts.lookup(&key('j')).is_some(), "Cmd-j binds");
        assert!(
            shortcuts.lookup(&key('l')).is_some(),
            "Cmd-l keeps its default"
        );
        assert!(config.validate());
    }

    /// `config.sample.toml` is the user-facing list of what can be bound, so
    /// it is one more thing that can drift away from the registry. Every
    /// bindable action must be documented there.
    ///
    /// A substring check, so a name contained in a longer documented name
    /// (`ViewClose` inside a hypothetical `ViewCloseAll`) would pass without
    /// its own entry. Good enough to catch a whole action going undocumented,
    /// which is the drift that actually happens.
    #[test]
    fn sample_config_documents_every_action() {
        let sample = include_str!("../../config.sample.toml");
        let undocumented: Vec<&str> = crate::protocol::action_specs()
            .iter()
            .map(|spec| spec.name)
            .filter(|name| !sample.contains(name))
            .collect();
        assert!(
            undocumented.is_empty(),
            "config.sample.toml does not document: {undocumented:?}"
        );
    }

    /// Bad action names and bad group references are reported together: one
    /// does not mask the other.
    #[test]
    fn validate_reports_bad_actions_and_bad_group_refs_together() {
        let toml_str = r#"
            [keybindings.command]
            "Alt-y" = "PaneFocusRigth"
            "Alt-u" = "@Z"
        "#;
        let config: Config = toml::from_str(toml_str).unwrap();
        assert_eq!(config.binding_problems().len(), 1);
        assert!(!config.validate());
    }
}
