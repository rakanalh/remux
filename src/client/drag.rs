//! A mouse drag that resizes something: where it started, where the pointer
//! is, and when the far side (the server) must next hear about it.
//!
//! The local layout can follow every motion event, but each `Resize` resizes
//! every PTY behind the content rect, so the sends are coalesced to one per
//! [`RESIZE_INTERVAL`] with a trailing send at [`DragGesture::deadline`].

use std::time::{Duration, Instant};

pub const RESIZE_INTERVAL: Duration = Duration::from_millis(40);

#[derive(Debug, Clone)]
pub struct DragGesture<T> {
    pub target: T,
    pub start: (u16, u16),
    pub at: (u16, u16),
    last_sent: Option<Instant>,
    dirty: bool,
}

impl<T> DragGesture<T> {
    pub fn press(target: T, at: (u16, u16)) -> Self {
        Self {
            target,
            start: at,
            at,
            last_sent: None,
            dirty: false,
        }
    }

    /// Record the pointer; `true` when it is on another cell.
    pub fn moved(&mut self, at: (u16, u16)) -> bool {
        let changed = at != self.at;
        self.at = at;
        changed
    }

    pub fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    /// Whether the caller must send now. A `true` answer counts as the send.
    pub fn send_due(&mut self, now: Instant) -> bool {
        let due = self.dirty
            && self
                .last_sent
                .is_none_or(|t| now.duration_since(t) >= RESIZE_INTERVAL);
        if due {
            self.dirty = false;
            self.last_sent = Some(now);
        }
        due
    }

    /// When the owed send falls due. It is computed from the stored send time,
    /// so motion events that arrive before it cannot push it back.
    pub fn deadline(&self) -> Option<Instant> {
        if !self.dirty {
            return None;
        }
        Some(match self.last_sent {
            Some(t) => t + RESIZE_INTERVAL,
            None => Instant::now(),
        })
    }

    /// The target, and whether a send is still owed.
    pub fn finish(self) -> (T, bool) {
        (self.target, self.dirty)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_send_after_a_change_is_due_at_once() {
        let mut g = DragGesture::press((), (3, 4));
        let now = Instant::now();
        assert!(!g.send_due(now));
        g.mark_dirty();
        assert!(g.send_due(now));
        assert!(!g.send_due(now));
    }

    #[test]
    fn a_second_change_inside_the_interval_waits_for_the_deadline() {
        let mut g = DragGesture::press((), (0, 0));
        let t0 = Instant::now();
        g.mark_dirty();
        assert!(g.send_due(t0));
        g.mark_dirty();
        let early = t0 + RESIZE_INTERVAL / 2;
        assert!(!g.send_due(early));
        assert_eq!(g.deadline(), Some(t0 + RESIZE_INTERVAL));
        assert!(g.send_due(t0 + RESIZE_INTERVAL));
        assert_eq!(g.deadline(), None);
    }

    #[test]
    fn nothing_owed_means_no_deadline() {
        let mut g = DragGesture::press((), (0, 0));
        assert_eq!(g.deadline(), None);
        g.mark_dirty();
        assert!(g.deadline().is_some());
        assert!(g.send_due(Instant::now()));
        assert_eq!(g.deadline(), None);
    }

    #[test]
    fn moved_reports_only_a_change_of_cell() {
        let mut g = DragGesture::press((), (5, 5));
        assert!(!g.moved((5, 5)));
        assert!(g.moved((6, 5)));
        assert_eq!(g.at, (6, 5));
        assert_eq!(g.start, (5, 5));
    }

    #[test]
    fn finish_reports_an_owed_send() {
        let mut g = DragGesture::press(7u8, (0, 0));
        let t0 = Instant::now();
        g.mark_dirty();
        assert!(g.send_due(t0));
        g.mark_dirty();
        assert!(!g.send_due(t0));
        assert_eq!(g.finish(), (7, true));

        let g = DragGesture::press(1u8, (0, 0));
        assert_eq!(g.finish(), (1, false));
    }
}
