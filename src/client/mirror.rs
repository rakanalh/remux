//! Client state of mirror mode: what an armed mirror fans out across, and the
//! `seq` each `SetMirror` request carries.

use std::collections::HashMap;

use crate::client::registry::ConnId;
use crate::client::view::ClientView;
use crate::protocol::{PaneId, ViewId};

/// What an armed mirror mode fans out across.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MirrorScope {
    /// The active tab of the session attached on `conn`. The server holds the
    /// pin and does the fan-out.
    Tab { conn: ConnId },
    /// The View on screen. The client does the fan-out, one `InputToPane` per
    /// distinct pane, because its cells can alias panes on any connection.
    View { id: ViewId },
}

/// One receiver of mirrored View input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MirrorTarget {
    pub conn: ConnId,
    pub pane_id: PaneId,
}

/// Every pane mirrored input in `view` reaches, in cell order, once each.
///
/// Rebuilt from the cells on every keystroke, so a cell added or removed since
/// the arm joins or leaves. Two cells aliasing one pane give one target, or the
/// pane would receive every key twice. A cell that has exited, lost its
/// connection, or has no connection yet is skipped, because a send to it
/// fails and marks it disconnected for good. A pending cell (a restored cell
/// not yet confirmed live) is skipped too, as it is for focused input: its pane
/// is not known to be the one that was saved.
///
/// A cell whose pane is shown in its own session by another client
/// (`is_session_visible`) is KEPT, unlike for focused input: mirror mode
/// promises every cell, and skipping such a cell would silently leave an agent
/// out.
pub fn view_mirror_targets(view: &ClientView) -> Vec<MirrorTarget> {
    let mut targets: Vec<MirrorTarget> = Vec::new();
    for cell in &view.cells {
        if cell.exited || cell.disconnected || cell.unavailable.is_some() || cell.pending.is_some()
        {
            continue;
        }
        if targets
            .iter()
            .any(|t| t.conn == cell.conn && t.pane_id == cell.pane_id)
        {
            continue;
        }
        targets.push(MirrorTarget {
            conn: cell.conn.clone(),
            pane_id: cell.pane_id,
        });
    }
    targets
}

/// The `seq` of the last `SetMirror` sent on each connection. The server
/// echoes it in `MirrorState`, which is how an answer is told apart from a
/// push sent before the latest request.
#[derive(Debug, Default)]
pub struct MirrorSeqs(HashMap<ConnId, u64>);

impl MirrorSeqs {
    /// The `seq` for the next `SetMirror` on `conn`.
    pub fn next(&mut self, conn: &ConnId) -> u64 {
        let seq = self.0.entry(conn.clone()).or_insert(0);
        *seq += 1;
        *seq
    }

    /// The `seq` of the last `SetMirror` sent on `conn`, or 0 before any.
    pub fn last(&self, conn: &ConnId) -> u64 {
        self.0.get(conn).copied().unwrap_or(0)
    }
}

/// What a `MirrorState { on, seq: msg_seq }` tells a client whose last
/// `SetMirror` on that connection carried `last_sent`: `Some(on)` to adopt,
/// or `None` to ignore it.
///
/// Only the state answering the latest request is adopted. An older one was
/// overtaken by a request the server has since answered or is about to: a
/// server-side end pushed before a re-arm crosses that re-arm on the wire, and
/// adopting it would clear a pin the server is setting again. No `SetMirror`
/// carries 0, so a state stamped 0 answers nothing this client asked.
pub fn apply_mirror_state(last_sent: u64, msg_seq: u64, on: bool) -> Option<bool> {
    (last_sent != 0 && msg_seq == last_sent).then_some(on)
}

/// Whether input in the View on screen (`active_view_id`) fans out to its
/// cells: a View scope armed on that View. The one test every View input path
/// (keys, `SendKey`, paste) shares.
pub fn mirrors_view(scope: Option<&MirrorScope>, active_view_id: Option<ViewId>) -> bool {
    matches!(scope, Some(MirrorScope::View { id }) if Some(*id) == active_view_id)
}

/// Whether `scope` still names what is on screen. A tab scope needs its
/// connection in the foreground and no View showing, because the server holds
/// a tab pin per connection and a View detaches the client from its session.
/// A View scope needs that View on screen; the foreground does not matter,
/// because each cell is addressed on its own connection.
pub fn mirror_scope_valid(
    scope: &MirrorScope,
    active_view_id: Option<ViewId>,
    foreground: &ConnId,
) -> bool {
    match scope {
        MirrorScope::Tab { conn } => active_view_id.is_none() && conn == foreground,
        MirrorScope::View { id } => active_view_id == Some(*id),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::view::{ClientView, PaneSnapshot, ViewCell};
    use crate::protocol::CellPending;

    fn snapshot(bracketed_paste: bool, session_visible: bool) -> PaneSnapshot {
        PaneSnapshot {
            cols: 10,
            rows: 5,
            cells: Vec::new(),
            cursor_x: 0,
            cursor_y: 0,
            cursor_visible: true,
            application_cursor_keys: false,
            bracketed_paste,
            session_visible,
        }
    }

    fn cell(id: u64, conn: ConnId, pane_id: u64, snap: Option<PaneSnapshot>) -> ViewCell {
        ViewCell {
            id,
            conn,
            pane_id,
            snapshot: snap,
            exited: false,
            disconnected: false,
            unavailable: None,
            pending: None,
            title: None,
        }
    }

    fn view(cells: Vec<ViewCell>) -> ClientView {
        let mut v = ClientView::new("v".to_string());
        v.cells = cells;
        v
    }

    fn target(conn: ConnId, pane_id: u64) -> MirrorTarget {
        MirrorTarget { conn, pane_id }
    }

    fn remote() -> ConnId {
        ConnId::Remote("mini".to_string())
    }

    #[test]
    fn view_targets_dedupe_by_connection_and_pane() {
        let v = view(vec![
            cell(1, ConnId::Local, 5, Some(snapshot(false, false))),
            cell(2, ConnId::Local, 5, Some(snapshot(false, false))),
            cell(3, remote(), 5, Some(snapshot(false, false))),
        ]);
        assert_eq!(
            view_mirror_targets(&v),
            vec![target(ConnId::Local, 5), target(remote(), 5)]
        );
    }

    #[test]
    fn view_targets_skip_exited_disconnected_and_unavailable_cells() {
        let mut exited = cell(1, ConnId::Local, 1, Some(snapshot(false, false)));
        exited.exited = true;
        let mut gone = cell(2, remote(), 2, Some(snapshot(false, false)));
        gone.disconnected = true;
        let mut unreachable = cell(3, remote(), 3, None);
        unreachable.unavailable = Some("not connected: mini".to_string());
        let live = cell(4, ConnId::Local, 4, Some(snapshot(false, false)));
        let v = view(vec![exited, gone, unreachable, live]);
        assert_eq!(view_mirror_targets(&v), vec![target(ConnId::Local, 4)]);
    }

    #[test]
    fn view_targets_skip_pending_cells() {
        let mut dormant = cell(1, ConnId::Local, 1, None);
        dormant.pending = Some(CellPending::Dormant);
        let mut unverified = cell(2, remote(), 2, None);
        unverified.pending = Some(CellPending::Unverified);
        let live = cell(3, ConnId::Local, 3, Some(snapshot(false, false)));
        let v = view(vec![dormant, unverified, live]);
        assert_eq!(view_mirror_targets(&v), vec![target(ConnId::Local, 3)]);
    }

    #[test]
    fn view_targets_keep_session_visible_cells() {
        let v = view(vec![cell(1, ConnId::Local, 9, Some(snapshot(false, true)))]);
        assert_eq!(view_mirror_targets(&v), vec![target(ConnId::Local, 9)]);
    }

    #[test]
    fn mirrors_view_only_for_a_view_scope_on_that_view() {
        let view = MirrorScope::View { id: 7 };
        let tab = MirrorScope::Tab {
            conn: ConnId::Local,
        };
        assert!(mirrors_view(Some(&view), Some(7)));
        assert!(!mirrors_view(Some(&view), Some(8)));
        assert!(!mirrors_view(Some(&view), None));
        assert!(!mirrors_view(Some(&tab), Some(7)));
        assert!(!mirrors_view(None, Some(7)));
    }

    #[test]
    fn scope_valid_for_a_view_needs_that_view_on_screen() {
        let scope = MirrorScope::View { id: 7 };
        let remote = remote();
        for (view, foreground, want) in [
            (Some(7), &ConnId::Local, true),
            (Some(7), &remote, true),
            (Some(8), &ConnId::Local, false),
            (None, &ConnId::Local, false),
        ] {
            assert_eq!(
                mirror_scope_valid(&scope, view, foreground),
                want,
                "view={view:?} foreground={foreground:?}"
            );
        }
    }

    #[test]
    fn mirror_state_adopts_current_seq_and_ignores_stale() {
        assert_eq!(apply_mirror_state(4, 4, false), Some(false));
        assert_eq!(apply_mirror_state(4, 4, true), Some(true));
        assert_eq!(apply_mirror_state(4, 3, false), None);
        assert_eq!(apply_mirror_state(4, 5, false), None);
        assert_eq!(apply_mirror_state(0, 0, false), None);
    }

    #[test]
    fn scope_valid_for_a_tab_needs_its_connection_in_front_and_no_view() {
        let remote = ConnId::Remote("mini".to_string());
        let tab = MirrorScope::Tab {
            conn: ConnId::Local,
        };
        for (view, foreground, want) in [
            (None, &ConnId::Local, true),
            (Some(7), &ConnId::Local, false),
            (None, &remote, false),
            (Some(7), &remote, false),
        ] {
            assert_eq!(
                mirror_scope_valid(&tab, view, foreground),
                want,
                "view={view:?} foreground={foreground:?}"
            );
        }
    }

    #[test]
    fn last_is_the_seq_most_recently_handed_out() {
        let mut seqs = MirrorSeqs::default();
        assert_eq!(seqs.last(&ConnId::Local), 0);
        seqs.next(&ConnId::Local);
        seqs.next(&ConnId::Local);
        assert_eq!(seqs.last(&ConnId::Local), 2);
        assert_eq!(seqs.last(&ConnId::Remote("mini".to_string())), 0);
    }

    #[test]
    fn each_connection_counts_its_own_requests_from_one() {
        let mut seqs = MirrorSeqs::default();
        let remote = ConnId::Remote("mini".to_string());
        assert_eq!(seqs.next(&ConnId::Local), 1);
        assert_eq!(seqs.next(&ConnId::Local), 2);
        assert_eq!(seqs.next(&remote), 1);
        assert_eq!(seqs.next(&ConnId::Local), 3);
    }
}
