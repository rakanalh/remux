//! The quota panel: how much of each coding agent's plan limits is used, on
//! the machine the user is looking at.
//!
//! The header's name and the numbers come from ONE field, `target`, so one
//! machine's numbers cannot appear under another machine's name. Reports are
//! kept per connection, and a switch shows the new machine's last report at
//! once.
//!
//! Nothing here can be selected, because a line has no action. `j`/`k` scroll.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, MouseEventKind};

use super::agents::overflow_cue;
use super::nav::{self, NavKey, LIST_HEADER_ROWS};
use super::{
    blank_grid, draw_text, draw_text_with, fit, text_columns, PanelFocus, PluginAction,
    PluginEvent, PluginRequest, SidebarPlugin,
};
use crate::client::registry::ConnId;
use crate::config::theme::CompositorTheme;
use crate::protocol::{
    clean_quota_text, CellColor, ProviderQuota, QuotaState, QuotaWindow, RenderCell,
    MAX_QUOTA_WINDOWS,
};

/// The longest a shown countdown may lag behind the clock.
const COUNTDOWN_STEP: Duration = Duration::from_secs(60);
const PAD: u16 = 1;
const MIN_BAR: usize = 4;
/// A label is not cut shorter than this to make room for a bar.
const MIN_LABEL: usize = 8;
const MAX_PROVIDERS: usize = 8;
/// `100%`
const PERCENT_WIDTH: usize = 4;
const RESET: &str = "reset";
/// Leaves the top quarter of its cell empty, so that bars on consecutive rows
/// do not touch. The fill and the track both use it and differ only in colour.
const BAR: char = '\u{2586}';

/// What one machine last reported, and when it arrived here. Its times are
/// relative to that moment on THIS machine's clock.
struct Report {
    providers: Vec<ProviderQuota>,
    at: Instant,
}

impl Report {
    /// When `window` resets, if it said.
    fn resets_at(&self, window: &QuotaWindow) -> Option<Instant> {
        self.at
            .checked_add(Duration::from_millis(window.resets_in_ms?))
    }
}

/// A report as this client shows it. The other end may be a build that does not
/// clean or bound what it sends.
fn bounded(providers: &[ProviderQuota]) -> Vec<ProviderQuota> {
    providers
        .iter()
        .filter_map(|p| {
            Some(ProviderQuota {
                name: clean_quota_text(&p.name)?,
                plan: p.plan.as_deref().and_then(clean_quota_text),
                state: p.state,
                windows: p
                    .windows
                    .iter()
                    .take(MAX_QUOTA_WINDOWS)
                    .map(|w| QuotaWindow {
                        label: clean_quota_text(&w.label).unwrap_or_else(|| "limit".into()),
                        used_percent: w.used_percent.min(100),
                        resets_in_ms: w.resets_in_ms,
                    })
                    .collect(),
                age_ms: p.age_ms,
            })
        })
        .take(MAX_PROVIDERS)
        .collect()
}

/// One line of the panel below its header.
#[derive(Debug, Clone, PartialEq)]
enum Line {
    Blank,
    Text(String),
    Provider { name: String, right: String },
    Window(WindowLine),
}

#[derive(Debug, Clone, PartialEq)]
struct WindowLine {
    label: String,
    /// `None` once the window has reset: the old percent is no longer true and
    /// the new one is not known yet.
    used_percent: Option<u8>,
    /// Time left to the reset, as shown.
    left: String,
    /// The number is from before a failed refresh.
    old: bool,
}

/// The column widths every window line of one paint shares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Columns {
    label: usize,
    bar: usize,
    percent: usize,
    left: usize,
}

impl Columns {
    /// Fit the lines into `width` columns: the time left is dropped first, then
    /// the bar. The label and the percent always stay, but one long label is cut
    /// rather than take the bar from every line.
    fn fit(width: usize, lines: &[Line]) -> Self {
        let windows = || {
            lines.iter().filter_map(|l| match l {
                Line::Window(w) => Some(w),
                _ => None,
            })
        };
        let widest = |text: fn(&WindowLine) -> &str| windows().map(|w| text_columns(text(w))).max();
        let left = widest(|w| &w.left).unwrap_or(0);
        let expired = windows().any(|w| w.used_percent.is_none());
        // Without a column for the time left, `reset` takes the percent's.
        let narrow_percent = if expired { RESET.len() } else { PERCENT_WIDTH };
        let label = widest(|w| &w.label)
            .unwrap_or(0)
            .min(width.saturating_sub(narrow_percent + 1));
        let beside_bar = width.saturating_sub(1 + MIN_BAR + 1 + narrow_percent);
        let label = if beside_bar >= MIN_LABEL {
            label.min(beside_bar)
        } else {
            label
        };
        let bar_beside = |right: usize| width.saturating_sub(label + 1 + 1 + right);
        let with_left = PERCENT_WIDTH + 1 + left;
        if left > 0 && bar_beside(with_left) >= MIN_BAR {
            return Self {
                label,
                bar: bar_beside(with_left),
                percent: PERCENT_WIDTH,
                left,
            };
        }
        let bar = bar_beside(narrow_percent);
        Self {
            label,
            bar: if bar >= MIN_BAR { bar } else { 0 },
            percent: narrow_percent,
            left: 0,
        }
    }
}

/// How many of `width` cells `percent` fills. Any use fills at least one, and
/// only 100% fills them all.
fn filled(percent: u8, width: usize) -> usize {
    match percent {
        _ if width == 0 => 0,
        0 => 0,
        100.. => width,
        p => ((usize::from(p) * width + 50) / 100).clamp(1, width.saturating_sub(1).max(1)),
    }
}

/// `2h10m`, `45m` or `3d`. Minutes are rounded up, so that a countdown never
/// reads zero before its end.
fn short_duration(d: Duration) -> String {
    let minutes = d.as_millis().div_ceil(60_000).max(1);
    match minutes {
        0..60 => format!("{minutes}m"),
        60..1440 if minutes.is_multiple_of(60) => format!("{}h", minutes / 60),
        60..1440 => format!("{}h{:02}m", minutes / 60, minutes % 60),
        _ => format!("{}d", (minutes + 720) / 1440),
    }
}

/// `text` broken at spaces into lines of at most `width` columns.
fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for word in text.split(' ') {
        match lines.last_mut() {
            Some(line) if text_columns(line) + 1 + text_columns(word) <= width => {
                line.push(' ');
                line.push_str(word);
            }
            _ => lines.push(word.to_string()),
        }
    }
    lines
}

fn machine_name(conn: &ConnId) -> &str {
    match conn {
        ConnId::Local => "local",
        ConnId::Remote(name) => name,
    }
}

pub struct QuotaPlugin {
    /// The machine the user is looking at, and whether it is connected. `None`
    /// until the client says.
    target: Option<(ConnId, bool)>,
    reports: HashMap<ConnId, Report>,
    /// First line shown.
    top: usize,
    /// The size last laid out, which bounds the scrolling.
    size: (u16, u16),
    /// When the countdowns were last brought up to date.
    drawn_at: Instant,
    redraw: bool,
    requests: Vec<PluginRequest>,
}

impl QuotaPlugin {
    pub fn new() -> Self {
        Self {
            target: None,
            reports: HashMap::new(),
            top: 0,
            size: (0, 0),
            drawn_at: Instant::now(),
            redraw: false,
            requests: Vec::new(),
        }
    }

    /// The target's report, while the target is connected.
    fn shown(&self) -> Option<&Report> {
        match &self.target {
            Some((conn, true)) => self.reports.get(conn),
            _ => None,
        }
    }

    fn lines(&self, width: usize, now: Instant) -> Vec<Line> {
        let text = |text: &str| wrap(text, width).into_iter().map(Line::Text);
        if matches!(self.target, Some((_, false))) {
            return text("not connected").collect();
        }
        let Some(report) = self.shown() else {
            return text("loading\u{2026}").collect();
        };
        let mut lines = Vec::new();
        for provider in &report.providers {
            if provider.state == QuotaState::NotInstalled {
                continue;
            }
            if !lines.is_empty() {
                lines.push(Line::Blank);
            }
            let failed = matches!(provider.state, QuotaState::Failed(_));
            let right = if failed && !provider.windows.is_empty() {
                let age = Duration::from_millis(provider.age_ms.unwrap_or(0))
                    + now.saturating_duration_since(report.at);
                format!("{} old", short_duration(age))
            } else {
                provider.plan.clone().unwrap_or_default()
            };
            lines.push(Line::Provider {
                name: provider.name.clone(),
                right,
            });
            match provider.state {
                QuotaState::Loading => lines.extend(text("loading\u{2026}")),
                QuotaState::SignedOut => lines.extend(text("no plan login")),
                QuotaState::Failed(_) if provider.windows.is_empty() => {
                    lines.extend(text("unavailable"));
                }
                QuotaState::Ready | QuotaState::Failed(_) | QuotaState::NotInstalled => {
                    lines.extend(
                        provider
                            .windows
                            .iter()
                            .map(|w| Line::Window(window_line(report, w, failed, now))),
                    );
                }
            }
        }
        if lines.is_empty() {
            lines.extend(text("no agent CLI found"));
        }
        lines
    }

    fn capacity(rows: u16) -> usize {
        usize::from(rows).saturating_sub(LIST_HEADER_ROWS)
    }

    /// The last line the window may start at.
    fn max_top(&self) -> usize {
        let (cols, rows) = self.size;
        self.lines(content_width(cols), Instant::now())
            .len()
            .saturating_sub(Self::capacity(rows))
    }

    /// When the numbers on screen are next out of date. Counted from a stored
    /// moment, because the client asks on every pass of its event loop.
    fn next_change(&self) -> Option<Instant> {
        let report = self.shown()?;
        let expiry = report
            .providers
            .iter()
            .flat_map(|p| &p.windows)
            .filter_map(|w| report.resets_at(w))
            .filter(|&at| at > self.drawn_at)
            .min();
        let step = report
            .providers
            .iter()
            .any(|p| !p.windows.is_empty())
            .then(|| self.drawn_at + COUNTDOWN_STEP);
        expiry.into_iter().chain(step).min()
    }

    /// Update the countdowns if they are due at `now`.
    fn tick_at(&mut self, now: Instant) {
        if self.next_change().is_some_and(|at| at <= now) {
            self.drawn_at = now;
            self.redraw = true;
        }
    }

    fn render_at(
        &self,
        cols: u16,
        rows: u16,
        focus: PanelFocus,
        theme: &CompositorTheme,
        now: Instant,
    ) -> Vec<Vec<RenderCell>> {
        let bg = theme.frame_bg.clone().unwrap_or(CellColor::Default);
        let mut grid = blank_grid(cols, rows, bg.clone());
        if grid.is_empty() {
            return grid;
        }
        let title = match &self.target {
            Some((conn, _)) => format!("quota \u{b7} {}", machine_name(conn)),
            None => "quota".to_string(),
        };
        nav::draw_header_bar(&mut grid, PAD, &title, focus, theme);

        let width = content_width(cols);
        let lines = self.lines(width, now);
        let columns = Columns::fit(width, &lines);
        let capacity = Self::capacity(rows);
        let top = self.top.min(lines.len().saturating_sub(capacity));
        for (i, line) in lines.iter().skip(top).take(capacity).enumerate() {
            let y = (LIST_HEADER_ROWS + i) as u16;
            paint_line(&mut grid, y, width, line, &columns, theme, &bg);
        }
        let below = lines.len().saturating_sub(top + capacity);
        if let Some(cue) = overflow_cue(top, below, width) {
            let dim = theme.sidebar_dim_fg.clone();
            draw_text(&mut grid, PAD, 1, &cue, dim, bg);
        }
        grid
    }
}

fn content_width(cols: u16) -> usize {
    usize::from(cols.saturating_sub(PAD))
}

fn window_line(report: &Report, window: &QuotaWindow, old: bool, now: Instant) -> WindowLine {
    let left = report
        .resets_at(window)
        .map(|at| at.saturating_duration_since(now));
    let expired = left == Some(Duration::ZERO);
    WindowLine {
        label: window.label.clone(),
        used_percent: (!expired).then_some(window.used_percent),
        left: match left {
            _ if expired => RESET.to_string(),
            Some(left) => short_duration(left),
            None => String::new(),
        },
        old,
    }
}

/// Paint one line at panel row `y`. `width` is what lies right of the padding.
fn paint_line(
    grid: &mut [Vec<RenderCell>],
    y: u16,
    width: usize,
    line: &Line,
    columns: &Columns,
    theme: &CompositorTheme,
    bg: &CellColor,
) {
    let fg = theme.status_bar_fg.clone();
    let dim = theme.sidebar_dim_fg.clone();
    let x = |column: usize| PAD + column as u16;
    match line {
        Line::Blank => {}
        Line::Text(text) => draw_text(grid, PAD, y, text, dim, bg.clone()),
        Line::Provider { name, right } => {
            draw_text_with(grid, PAD, y, name, fg, bg.clone(), true);
            let right = fit(right, width.saturating_sub(text_columns(name) + 1));
            let at = x(width - text_columns(&right));
            draw_text(grid, at, y, &right, dim, bg.clone());
        }
        Line::Window(window) => {
            let text_fg = if window.old { dim.clone() } else { fg };
            let label = fit(&window.label, columns.label);
            draw_text(grid, PAD, y, &label, text_fg.clone(), bg.clone());

            let bar_at = columns.label + 1;
            let percent = window.used_percent.unwrap_or(0);
            let full = filled(percent, columns.bar);
            let fill_fg = match percent {
                _ if window.old => dim.clone(),
                90.. => theme.tab_bell_fg.clone(),
                75.. => theme.tab_activity_fg.clone(),
                _ => theme.tab_silent_fg.clone(),
            };
            let bar = BAR.to_string().repeat(full);
            draw_text(grid, x(bar_at), y, &bar, fill_fg, bg.clone());
            let rest = BAR.to_string().repeat(columns.bar - full);
            draw_text(grid, x(bar_at + full), y, &rest, dim.clone(), bg.clone());

            let left_at = width - columns.left;
            let percent_end = if columns.left > 0 { left_at - 1 } else { width };
            let percent = match window.used_percent {
                Some(p) => format!("{p}%"),
                None if columns.left == 0 => RESET.to_string(),
                None => String::new(),
            };
            let percent_at = percent_end - text_columns(&percent).min(columns.percent);
            draw_text(grid, x(percent_at), y, &percent, text_fg, bg.clone());
            if columns.left > 0 {
                let at = width - text_columns(&window.left);
                draw_text(grid, x(at), y, &window.left, dim, bg.clone());
            }
        }
    }
}

impl Default for QuotaPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl SidebarPlugin for QuotaPlugin {
    fn title(&self) -> &str {
        "Quota"
    }

    fn min_size(&self) -> (u16, u16) {
        (14, 3)
    }

    fn render(
        &self,
        cols: u16,
        rows: u16,
        focus: PanelFocus,
        theme: &CompositorTheme,
    ) -> Vec<Vec<RenderCell>> {
        self.render_at(cols, rows, focus, theme, Instant::now())
    }

    fn on_key(&mut self, key: KeyEvent) -> PluginAction {
        if key.code == KeyCode::Char('r') {
            if let Some((conn, true)) = &self.target {
                self.requests
                    .push(PluginRequest::RefreshQuota { conn: conn.clone() });
            }
            return PluginAction::None;
        }
        let max = self.max_top();
        let top = self.top.min(max);
        self.top = match nav::nav_key(&key) {
            Some(NavKey::Down) => (top + 1).min(max),
            Some(NavKey::Up) => top.saturating_sub(1),
            Some(NavKey::First) => 0,
            Some(NavKey::Last) => max,
            Some(NavKey::Activate) | None => return PluginAction::None,
        };
        PluginAction::Redraw
    }

    fn on_mouse(&mut self, _x: u16, _y: u16, _kind: MouseEventKind) -> PluginAction {
        PluginAction::None
    }

    fn on_event(&mut self, ev: &PluginEvent) {
        match ev {
            PluginEvent::Quota { conn, providers } => {
                let at = Instant::now();
                self.reports.insert(
                    conn.clone(),
                    Report {
                        providers: bounded(providers),
                        at,
                    },
                );
                self.drawn_at = at;
            }
            PluginEvent::QuotaTarget { conn, connected } => {
                let target = Some((conn.clone(), *connected));
                if self.target != target {
                    self.target = target;
                    self.top = 0;
                    self.drawn_at = Instant::now();
                    self.redraw = true;
                }
            }
            // The account may be another one after a reconnect.
            PluginEvent::ConnectionLost { conn } => {
                self.reports.remove(conn);
            }
            PluginEvent::SessionTree { .. }
            | PluginEvent::Agents { .. }
            | PluginEvent::PaneTitle { .. }
            | PluginEvent::FocusedCwd { .. }
            | PluginEvent::FocusedPane { .. }
            | PluginEvent::DirectoryListing { .. }
            | PluginEvent::Views { .. } => {}
        }
    }

    fn on_size(&mut self, cols: u16, rows: u16) {
        self.size = (cols, rows);
    }

    fn poll_after(&self) -> Option<Duration> {
        self.next_change()
            .map(|at| at.saturating_duration_since(Instant::now()))
    }

    fn tick(&mut self) {
        self.tick_at(Instant::now());
    }

    fn take_redraw(&mut self) -> bool {
        std::mem::take(&mut self.redraw)
    }

    fn take_requests(&mut self) -> Vec<PluginRequest> {
        std::mem::take(&mut self.requests)
    }

    fn wants_quota(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::QuotaError;
    use crossterm::event::KeyModifiers;

    fn mini() -> ConnId {
        ConnId::Remote("Mini".into())
    }

    fn window(label: &str, used_percent: u8, secs: Option<u64>) -> QuotaWindow {
        QuotaWindow {
            label: label.into(),
            used_percent,
            resets_in_ms: secs.map(|s| s * 1000),
        }
    }

    fn provider(name: &str, state: QuotaState, windows: Vec<QuotaWindow>) -> ProviderQuota {
        ProviderQuota {
            name: name.into(),
            plan: (!windows.is_empty()).then(|| "max".into()),
            state,
            age_ms: (!windows.is_empty()).then_some(0),
            windows,
        }
    }

    fn both() -> Vec<ProviderQuota> {
        vec![
            provider(
                "Claude",
                QuotaState::Ready,
                vec![
                    window("5h", 31, Some(7800)),
                    window("week", 92, Some(3 * 86400)),
                ],
            ),
            provider(
                "Codex",
                QuotaState::Ready,
                vec![window("30d", 0, Some(21 * 86400))],
            ),
        ]
    }

    /// A panel looking at `conn`, which reported `providers`, and the moment
    /// the report arrived.
    fn panel(conn: ConnId, providers: Vec<ProviderQuota>) -> (QuotaPlugin, Instant) {
        let mut p = QuotaPlugin::new();
        p.on_event(&PluginEvent::QuotaTarget {
            conn: conn.clone(),
            connected: true,
        });
        p.on_event(&PluginEvent::Quota {
            conn: conn.clone(),
            providers,
        });
        let at = p.reports[&conn].at;
        (p, at)
    }

    fn painted_at(p: &QuotaPlugin, cols: u16, rows: u16, now: Instant) -> Vec<String> {
        let theme = CompositorTheme::default();
        let grid = p.render_at(cols, rows, PanelFocus::Inactive, &theme, now);
        assert_eq!(grid.len(), usize::from(rows));
        grid.iter()
            .map(|row| {
                assert_eq!(row.len(), usize::from(cols));
                row.iter()
                    .map(|c| c.c)
                    .collect::<String>()
                    .trim_end()
                    .into()
            })
            .collect()
    }

    fn painted(p: &QuotaPlugin, cols: u16, rows: u16) -> Vec<String> {
        painted_at(p, cols, rows, Instant::now())
    }

    /// The filled and the empty cells of the bar on panel row `y`, told apart
    /// by colour because both are drawn with one glyph.
    fn bar_cells(p: &QuotaPlugin, cols: u16, rows: u16, now: Instant, y: usize) -> (usize, usize) {
        let theme = CompositorTheme::default();
        let grid = p.render_at(cols, rows, PanelFocus::Inactive, &theme, now);
        let bar = grid[y].iter().filter(|c| c.c == BAR);
        let track = bar.clone().filter(|c| c.fg == theme.sidebar_dim_fg).count();
        (bar.count() - track, track)
    }

    fn press(p: &mut QuotaPlugin, c: char) -> PluginAction {
        p.on_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE))
    }

    #[test]
    fn the_panel_names_its_machine_and_draws_a_bar_per_window() {
        let (p, at) = panel(mini(), both());
        assert_eq!(
            painted_at(&p, 29, 9, at),
            [
                " quota \u{b7} Mini",
                "",
                " Claude                   max",
                " 5h   \u{2586}\u{2586}\u{2586}\u{2586}\u{2586}\u{2586}\u{2586}\u{2586}\u{2586}\u{2586}\u{2586}\u{2586}  31% 2h10m",
                " week \u{2586}\u{2586}\u{2586}\u{2586}\u{2586}\u{2586}\u{2586}\u{2586}\u{2586}\u{2586}\u{2586}\u{2586}  92%    3d",
                "",
                " Codex                    max",
                " 30d  \u{2586}\u{2586}\u{2586}\u{2586}\u{2586}\u{2586}\u{2586}\u{2586}\u{2586}\u{2586}\u{2586}\u{2586}   0%   21d",
                "",
            ]
        );
        let fill = |y| bar_cells(&p, 29, 9, at, y);
        assert_eq!([fill(3), fill(4), fill(7)], [(4, 8), (11, 1), (0, 12)]);
    }

    #[test]
    fn a_narrowing_panel_drops_the_time_then_the_bar_and_never_the_percent() {
        let (p, at) = panel(ConnId::Local, both());
        let mut before = (true, true);
        for cols in (14..=60).rev() {
            let rows = painted_at(&p, cols, 9, at);
            let row = &rows[4];
            assert!(
                row.starts_with(" week") && row.contains("92%"),
                "{cols}: {row}"
            );
            let has = (row.ends_with("3d"), row.contains(BAR));
            assert!(
                !has.0 || has.1,
                "the bar goes after the time: {cols}: {row}"
            );
            assert!(
                (before.0 || !has.0) && (before.1 || !has.1),
                "narrower never shows more: {cols}: {row}"
            );
            before = has;
        }
        assert_eq!(
            before,
            (false, false),
            "at 14 columns only the percent is left"
        );
    }

    #[test]
    fn a_bar_shows_any_use_and_is_full_only_at_the_limit() {
        for width in 4..40 {
            assert_eq!(filled(0, width), 0);
            assert_eq!(filled(1, width), 1);
            assert_eq!(filled(99, width), width - 1);
            assert_eq!(filled(100, width), width);
        }
        assert_eq!(filled(50, 10), 5);
        assert_eq!(filled(50, 0), 0);
    }

    #[test]
    fn a_long_label_is_cut_before_the_bars_go() {
        let quota = |label: &str| {
            vec![provider(
                "Claude",
                QuotaState::Ready,
                vec![window("5h", 50, Some(7800)), window(label, 50, Some(7800))],
            )]
        };
        let (p, at) = panel(ConnId::Local, quota("week A very long model n"));
        for cols in 19..=40 {
            let rows = painted_at(&p, cols, 5, at);
            assert!(rows[3].contains(BAR), "{cols}: {}", rows[3]);
            assert!(rows[4].starts_with(" week A v"), "{cols}: {}", rows[4]);
            assert!(rows[4].contains("50%"), "{cols}: {}", rows[4]);
        }
        let (p, at) = panel(ConnId::Local, quota("week Opus"));
        for cols in 15..=18 {
            let rows = painted_at(&p, cols, 5, at);
            assert!(rows[4].starts_with(" week Opus"), "{cols}: {}", rows[4]);
        }
    }

    /// Text whose width as a string is not the sum of its characters' widths.
    fn odd_texts() -> [String; 2] {
        ["\u{1b}".repeat(60), "\u{260e}\u{fe0f}".repeat(40)]
    }

    #[test]
    fn odd_text_from_a_remote_is_cleaned_when_it_arrives() {
        for text in odd_texts() {
            let mut quota = provider(&text, QuotaState::Ready, vec![window(&text, 250, None)]);
            quota.plan = Some(text.clone());
            let mut named = quota.clone();
            named.name = "a\u{202e}b".into();
            let (p, _) = panel(mini(), vec![quota, named]);
            let kept = &p.reports[&mini()].providers;
            assert_eq!(kept.last().unwrap().name, "ab");
            for p in kept {
                for text in [Some(&p.name), p.plan.as_ref(), Some(&p.windows[0].label)] {
                    let text = text.map_or("", String::as_str);
                    assert!(text.chars().count() <= 24, "{text:?}");
                    assert!(!text.contains(['\u{1b}', '\u{fe0f}']), "{text:?}");
                }
                assert_eq!(p.windows[0].used_percent, 100);
            }
            painted(&p, 30, 8);
        }
    }

    #[test]
    fn odd_text_is_measured_as_it_is_drawn() {
        for text in odd_texts() {
            let (mut p, at) = panel(mini(), vec![]);
            let mut quota = provider(&text, QuotaState::Ready, vec![window(&text, 5, Some(60))]);
            quota.plan = Some(text.clone());
            let mut named = quota.clone();
            named.name = "Claude".into();
            p.reports.get_mut(&mini()).unwrap().providers = vec![quota, named];
            for cols in 14..=60 {
                painted_at(&p, cols, 8, at);
            }
        }
    }

    #[test]
    fn a_report_is_cut_to_a_bounded_number_of_lines() {
        let many = provider(
            "Claude",
            QuotaState::Ready,
            vec![window("5h", 1, None); 500],
        );
        let (p, _) = panel(mini(), vec![many; 500]);
        let kept = &p.reports[&mini()].providers;
        assert_eq!((kept.len(), kept[0].windows.len()), (8, 16));
    }

    #[test]
    fn the_fill_colour_follows_the_percent() {
        let theme = CompositorTheme::default();
        for (percent, want) in [
            (74, &theme.tab_silent_fg),
            (75, &theme.tab_activity_fg),
            (89, &theme.tab_activity_fg),
            (90, &theme.tab_bell_fg),
        ] {
            let quota = vec![provider(
                "Claude",
                QuotaState::Ready,
                vec![window("5h", percent, None)],
            )];
            let (p, at) = panel(ConnId::Local, quota);
            let grid = p.render_at(30, 4, PanelFocus::Inactive, &theme, at);
            let cell = grid[3].iter().find(|c| c.c == BAR).unwrap();
            assert_eq!(&cell.fg, want, "{percent}%");
        }
    }

    #[test]
    fn durations_are_short_and_round_up() {
        for (secs, want) in [
            (0, "1m"),
            (59, "1m"),
            (61, "2m"),
            (3600, "1h"),
            (7799, "2h10m"),
            (3 * 86400 - 1, "3d"),
        ] {
            assert_eq!(short_duration(Duration::from_secs(secs)), want);
        }
    }

    #[test]
    fn a_window_past_its_reset_shows_no_percent() {
        let quota = vec![provider(
            "Claude",
            QuotaState::Ready,
            vec![window("5h", 31, Some(5)), window("week", 92, Some(900))],
        )];
        let (p, at) = panel(ConnId::Local, quota);
        assert!(painted_at(&p, 30, 5, at + Duration::from_secs(4))[3].contains("31%"));
        for cols in [30, 20, 14] {
            let now = at + Duration::from_secs(5);
            let rows = painted_at(&p, cols, 5, now);
            let row = &rows[3];
            assert!(row.ends_with("reset"), "{cols}: {row}");
            assert!(!row.contains('%'), "{cols}: {row}");
            assert_eq!(bar_cells(&p, cols, 5, now, 3).0, 0, "{cols}: {row}");
            assert!(rows[4].contains("92%"), "{cols}: the other window stays");
        }
    }

    #[test]
    fn a_tick_is_asked_for_at_the_next_expiry_or_minute_from_a_stored_moment() {
        let quota = |secs| {
            vec![provider(
                "Claude",
                QuotaState::Ready,
                vec![window("5h", 31, Some(secs))],
            )]
        };
        let secs = Duration::from_secs;
        let (mut p, at) = panel(ConnId::Local, quota(5));
        assert!(p.take_redraw(), "the new target");
        assert_eq!(p.next_change(), Some(at + secs(5)));
        p.tick_at(at + secs(4));
        assert!(!p.take_redraw());
        p.tick_at(at + secs(5));
        assert!(p.take_redraw());
        assert!(!p.take_redraw(), "taken once");
        assert_eq!(p.next_change(), Some(at + secs(65)), "the expiry is past");
        let (p, at) = panel(ConnId::Local, quota(500));
        assert_eq!(p.next_change(), Some(at + secs(60)));
        let (p, _) = panel(ConnId::Local, vec![]);
        assert_eq!(p.next_change(), None, "nothing on screen moves");
    }

    #[test]
    fn each_machine_keeps_its_own_numbers() {
        let one = |percent| {
            vec![provider(
                "Claude",
                QuotaState::Ready,
                vec![window("5h", percent, None)],
            )]
        };
        let (mut p, _) = panel(ConnId::Local, one(31));
        let target = |conn: ConnId, connected| PluginEvent::QuotaTarget { conn, connected };
        p.on_event(&PluginEvent::Quota {
            conn: mini(),
            providers: one(77),
        });
        let local = painted(&p, 30, 5).join("\n");
        assert!(local.contains("local") && local.contains("31%") && !local.contains("77%"));

        p.take_redraw();
        p.on_event(&target(mini(), true));
        assert!(p.take_redraw(), "a new target repaints");
        let remote = painted(&p, 30, 5).join("\n");
        assert!(remote.contains("Mini") && remote.contains("77%") && !remote.contains("31%"));
        p.on_event(&target(mini(), true));
        assert!(!p.take_redraw(), "the same target does not");

        p.on_event(&PluginEvent::ConnectionLost { conn: mini() });
        p.on_event(&target(mini(), false));
        assert_eq!(painted(&p, 30, 5)[2], " not connected");
        p.on_event(&target(mini(), true));
        assert_eq!(
            painted(&p, 30, 5)[2],
            " loading\u{2026}",
            "the old report is gone"
        );
        p.on_event(&target(ConnId::Local, true));
        assert!(painted(&p, 30, 5).join("\n").contains("31%"));
    }

    #[test]
    fn every_state_is_said_in_words() {
        let show = |providers| {
            let (p, _) = panel(ConnId::Local, providers);
            painted(&p, 14, 7)[2..].to_vec()
        };
        let state = |name, state| provider(name, state, vec![]);
        assert_eq!(
            show(vec![
                state("Claude", QuotaState::NotInstalled),
                state("Codex", QuotaState::NotInstalled)
            ]),
            [" no agent CLI", " found", "", "", ""]
        );
        assert_eq!(
            show(vec![
                state("Claude", QuotaState::SignedOut),
                state("Codex", QuotaState::Failed(QuotaError::Exited))
            ]),
            [" Claude", " no plan login", "", " Codex", " unavailable"]
        );
        assert_eq!(
            show(vec![
                state("Claude", QuotaState::NotInstalled),
                state("Codex", QuotaState::Loading)
            ]),
            [" Codex", " loading\u{2026}", "", "", ""]
        );
    }

    #[test]
    fn old_numbers_are_dimmed_and_say_their_age() {
        let mut quota = provider(
            "Claude",
            QuotaState::Failed(QuotaError::Timeout),
            vec![window("5h", 95, Some(7800))],
        );
        quota.age_ms = Some(11 * 60_000);
        let (p, at) = panel(ConnId::Local, vec![quota]);
        let now = at + Duration::from_secs(60);
        let rows = painted_at(&p, 30, 4, now);
        assert!(rows[2].ends_with("12m old"), "{rows:?}");
        assert!(rows[3].contains("95%"));
        let theme = CompositorTheme::default();
        let grid = p.render_at(30, 4, PanelFocus::Inactive, &theme, now);
        assert!(grid[3]
            .iter()
            .filter(|c| c.c != ' ')
            .all(|c| c.fg == theme.sidebar_dim_fg));
    }

    #[test]
    fn too_many_lines_scroll_and_say_how_many_are_hidden() {
        let (mut p, _) = panel(ConnId::Local, both());
        p.on_size(30, 5);
        assert_eq!(painted(&p, 30, 5)[1], " \u{2193} 3 more");
        assert_eq!(press(&mut p, 'k'), PluginAction::Redraw);
        assert_eq!(
            painted(&p, 30, 5)[1],
            " \u{2193} 3 more",
            "no wrap at the top"
        );
        press(&mut p, 'j');
        let rows = painted(&p, 30, 5);
        assert_eq!(rows[1], " \u{2191} 1 \u{2193} 2 more");
        assert!(rows[2].starts_with(" 5h"));
        press(&mut p, 'G');
        press(&mut p, 'j');
        let rows = painted(&p, 30, 5);
        assert_eq!(rows[1], " \u{2191} 3 more");
        assert!(rows[4].starts_with(" 30d"));
        press(&mut p, 'g');
        assert!(painted(&p, 30, 5)[2].starts_with(" Claude"));
    }

    #[test]
    fn r_asks_the_machine_on_screen_for_new_numbers() {
        let (mut p, _) = panel(mini(), both());
        press(&mut p, 'r');
        assert_eq!(
            p.take_requests(),
            [PluginRequest::RefreshQuota { conn: mini() }]
        );
        assert!(p.take_requests().is_empty());
        p.on_event(&PluginEvent::QuotaTarget {
            conn: mini(),
            connected: false,
        });
        press(&mut p, 'r');
        assert!(p.take_requests().is_empty(), "nobody to ask");
    }
}
