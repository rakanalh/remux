//! Checking a restored View's remote cells against their remotes.
//!
//! A restore marks every remote cell [`CellPending::Unverified`], because the
//! local server never talks to a remote. Each client checks those cells over
//! its own connections and sends the local server a
//! [`ClientMessage::ViewCellsVerified`](crate::protocol::ClientMessage::ViewCellsVerified).
//! The server applies the first verdict for a cell and ignores the rest, so
//! every client can verify on its own.
//!
//! This module is pure: [`Verifier::plan`] says what to do about each remote,
//! [`Verifier::verdict`] turns one remote's session tree into verdicts, and the
//! event loop performs both.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::time::{Duration, Instant};

use crate::client::registry::{FailKind, RemoteState};
use crate::protocol::{
    CellId, CellPending, ConnDescriptor, FolderTreeEntry, PaneId, SessionTreeEntry, ViewId,
    ViewInfo,
};

/// A restored cell on a remote that still waits for a verdict.
#[derive(Debug, Clone, PartialEq)]
pub struct PendingCell {
    pub view: ViewId,
    pub cell: CellId,
    pub remote: String,
    pub pane: PaneId,
    pub pending: CellPending,
    /// The remote's `state_id` when the cell was added.
    pub origin: Option<String>,
}

/// The pending remote cells of every view in a raw `ViewList`.
pub fn pending_remote_cells(infos: &[ViewInfo]) -> Vec<PendingCell> {
    infos
        .iter()
        .flat_map(|v| {
            v.cells
                .iter()
                .filter_map(move |c| match (&c.conn, c.pending) {
                    (ConnDescriptor::Remote(remote), Some(pending)) => Some(PendingCell {
                        view: v.id,
                        cell: c.id,
                        remote: remote.clone(),
                        pane: c.pane_id,
                        pending,
                        origin: c.origin.clone(),
                    }),
                    _ => None,
                })
        })
        .collect()
}

/// Whether a view is shown before a verdict. A view whose every cell is
/// unverified could turn out to have no cell at all, and a view that is
/// dropped then must never have been listed. An empty view is shown, because
/// `ViewCreate` makes one before its cells are added.
pub fn is_shown(info: &ViewInfo) -> bool {
    info.cells.is_empty()
        || !info
            .cells
            .iter()
            .all(|c| c.pending == Some(CellPending::Unverified))
}

/// How long a connected remote has to answer a tree request. It is asked a
/// second time, and if it still has not answered after another wait it is
/// handled like a connection that was lost.
pub const TREE_WAIT: Duration = Duration::from_secs(15);

/// What to do about one remote with unverified cells.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// Start the background dial. Done once per client run.
    Dial(String),
    /// Dial again a remote that was connected in this client run and then
    /// lost, before its tree arrived. Done once per client run.
    Redial(String),
    /// Ask the connected remote for its session tree.
    AskTree(String),
    /// The remote did not answer two tree requests: drop the connection, so
    /// that it is redialled once like a lost one.
    Abandon(String),
    /// The remote runs another protocol version, so this client cannot judge
    /// its cells. They stay unverified and are labelled; no verdict is sent.
    Mismatch(String),
    /// The remote cannot be reached: its unverified cells are gone.
    Unreachable(String),
}

/// One view's verdict, as [`ClientMessage::ViewCellsVerified`] carries it.
///
/// [`ClientMessage::ViewCellsVerified`]: crate::protocol::ClientMessage::ViewCellsVerified
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Verdict {
    pub view: ViewId,
    pub live: Vec<CellId>,
    pub dormant: Vec<CellId>,
    pub gone: Vec<CellId>,
}

impl Verdict {
    fn is_empty(&self) -> bool {
        self.live.is_empty() && self.dormant.is_empty() && self.gone.is_empty()
    }
}

/// The panes a remote's session tree reports.
#[derive(Debug, Default)]
pub struct RemoteTree {
    pub live: HashSet<PaneId>,
    pub dormant: HashSet<PaneId>,
    pub state_id: Option<String>,
}

impl RemoteTree {
    pub fn from_tree(
        folders: &[FolderTreeEntry],
        unfiled: &[SessionTreeEntry],
        dormant_panes: &[PaneId],
        state_id: Option<String>,
    ) -> Self {
        let live = folders
            .iter()
            .flat_map(|f| f.sessions.iter())
            .chain(unfiled.iter())
            .flat_map(|s| s.tabs.iter())
            .flat_map(|t| t.panes.iter())
            .map(|p| p.id)
            .collect();
        RemoteTree {
            live,
            dormant: dormant_panes.iter().copied().collect(),
            state_id,
        }
    }
}

/// What one client remembers between verification passes.
#[derive(Debug, Default)]
pub struct Verifier {
    /// Remotes dialled for verification in this client run. Each is dialled
    /// at most once, so a remote that keeps failing is not dialled in a loop.
    dialled: HashSet<String>,
    /// Remotes redialled after a loss, also at most once.
    redialled: HashSet<String>,
    /// Remotes already reported as a mismatch, so it is logged and labelled
    /// once.
    mismatched: HashSet<String>,
    /// Remotes asked for a tree that has not arrived yet.
    asked: HashMap<String, Ask>,
}

/// An outstanding tree request.
#[derive(Debug, Clone, Copy)]
struct Ask {
    at: Instant,
    repeated: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Live,
    Dormant,
    Gone,
}

impl Verifier {
    /// The steps for every remote that has an unverified cell, by name, at
    /// time `now`. `state` is the remote's state in this client, `failure` why
    /// it is `Failed`, and `configured` whether this client can dial it. A
    /// `Dormant` cell never causes a step: it is re-judged on the remote's
    /// next tree, and an unreachable remote does not make it gone.
    pub fn plan(
        &mut self,
        cells: &[PendingCell],
        state: impl Fn(&str) -> RemoteState,
        failure: impl Fn(&str) -> Option<FailKind>,
        configured: impl Fn(&str) -> bool,
        now: Instant,
    ) -> Vec<Step> {
        let remotes: BTreeSet<&str> = cells
            .iter()
            .filter(|c| c.pending == CellPending::Unverified)
            .map(|c| c.remote.as_str())
            .collect();
        self.asked.retain(|r, _| remotes.contains(r.as_str()));
        let mut steps = Vec::new();
        for remote in remotes {
            let name = || remote.to_string();
            let step = match state(remote) {
                RemoteState::Connected => match self.asked.get(remote).copied() {
                    None => {
                        self.asked.insert(
                            name(),
                            Ask {
                                at: now,
                                repeated: false,
                            },
                        );
                        Some(Step::AskTree(name()))
                    }
                    Some(ask) if now.saturating_duration_since(ask.at) < TREE_WAIT => None,
                    Some(ask) if !ask.repeated => {
                        self.asked.insert(
                            name(),
                            Ask {
                                at: now,
                                repeated: true,
                            },
                        );
                        Some(Step::AskTree(name()))
                    }
                    Some(_) => {
                        self.asked.remove(remote);
                        Some(Step::Abandon(name()))
                    }
                },
                RemoteState::Connecting | RemoteState::Disconnected => None,
                RemoteState::NotConnected
                    if configured(remote) && !self.dialled.contains(remote) =>
                {
                    self.dialled.insert(name());
                    Some(Step::Dial(name()))
                }
                RemoteState::Failed(_) => match failure(remote) {
                    Some(FailKind::Skew) => self
                        .mismatched
                        .insert(name())
                        .then(|| Step::Mismatch(name())),
                    Some(FailKind::Lost)
                        if configured(remote) && !self.redialled.contains(remote) =>
                    {
                        self.redialled.insert(name());
                        Some(Step::Redial(name()))
                    }
                    _ => Some(Step::Unreachable(name())),
                },
                RemoteState::NotConnected => Some(Step::Unreachable(name())),
            };
            steps.extend(step);
        }
        steps
    }

    /// When the next unanswered tree request runs out of time, for the event
    /// loop's timer. Read from the stored request time, so a loop that wakes
    /// for other reasons never pushes it back.
    pub fn next_deadline(&self) -> Option<Instant> {
        self.asked.values().map(|a| a.at + TREE_WAIT).min()
    }

    /// Forget an outstanding tree request, so that the next plan asks again.
    /// Called when the connection the request went out on closed.
    pub fn connection_closed(&mut self, remote: &str) {
        self.asked.remove(remote);
    }

    /// The verdicts that `remote`'s tree gives its pending cells. Only an
    /// entry that changes a cell is produced: a `Dormant` cell whose pane is
    /// still dormant yields none, so a pushed tree that changes nothing sends
    /// nothing. A pane in both sets, from a tree built during a resurrect, is
    /// live. A cell whose `origin` differs from the tree's `state_id` is gone
    /// whatever its pane id, because the remote lost its state and reissued
    /// pane ids; when either side has no id, the pane id alone decides.
    pub fn verdict(
        &mut self,
        remote: &str,
        cells: &[PendingCell],
        tree: &RemoteTree,
    ) -> Vec<Verdict> {
        self.asked.remove(remote);
        group(cells.iter().filter(|c| c.remote == remote).filter_map(|c| {
            let reset = matches!((&c.origin, &tree.state_id), (Some(a), Some(b)) if a != b);
            let kind = if reset {
                Kind::Gone
            } else if tree.live.contains(&c.pane) {
                Kind::Live
            } else if tree.dormant.contains(&c.pane) {
                Kind::Dormant
            } else {
                Kind::Gone
            };
            (kind != Kind::Dormant || c.pending != CellPending::Dormant).then_some((c, kind))
        }))
    }

    /// Every unverified cell on `remote` is gone, because this client cannot
    /// reach it. `Dormant` cells are kept.
    pub fn unreachable(&self, remote: &str, cells: &[PendingCell]) -> Vec<Verdict> {
        group(
            cells
                .iter()
                .filter(|c| c.remote == remote && c.pending == CellPending::Unverified)
                .map(|c| (c, Kind::Gone)),
        )
    }
}

fn group<'a>(entries: impl Iterator<Item = (&'a PendingCell, Kind)>) -> Vec<Verdict> {
    let mut by_view: BTreeMap<ViewId, Verdict> = BTreeMap::new();
    for (c, kind) in entries {
        let v = by_view.entry(c.view).or_insert_with(|| Verdict {
            view: c.view,
            ..Verdict::default()
        });
        match kind {
            Kind::Live => v.live.push(c.cell),
            Kind::Dormant => v.dormant.push(c.cell),
            Kind::Gone => v.gone.push(c.cell),
        }
    }
    by_view.into_values().filter(|v| !v.is_empty()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::CellInfo;

    fn cell(view: ViewId, id: CellId, remote: &str, pane: PaneId, p: CellPending) -> PendingCell {
        PendingCell {
            view,
            cell: id,
            remote: remote.to_string(),
            pane,
            pending: p,
            origin: None,
        }
    }

    fn unverified(view: ViewId, id: CellId, remote: &str, pane: PaneId) -> PendingCell {
        cell(view, id, remote, pane, CellPending::Unverified)
    }

    fn tree(live: &[PaneId], dormant: &[PaneId]) -> RemoteTree {
        RemoteTree {
            live: live.iter().copied().collect(),
            dormant: dormant.iter().copied().collect(),
            state_id: None,
        }
    }

    #[test]
    fn a_cell_from_a_remote_that_lost_its_state_is_gone() {
        let mut v = Verifier::default();
        let with = |origin: Option<&str>| PendingCell {
            origin: origin.map(str::to_string),
            ..unverified(1, 1, "mini", 7)
        };
        let t = |id: Option<&str>| RemoteTree {
            state_id: id.map(str::to_string),
            ..tree(&[7], &[])
        };
        let kind = |v: &mut Verifier, c: PendingCell, t: RemoteTree| {
            let got = v.verdict("mini", &[c], &t);
            (got[0].live.len(), got[0].gone.len())
        };
        assert_eq!(kind(&mut v, with(Some("a")), t(Some("a"))), (1, 0));
        assert_eq!(kind(&mut v, with(Some("a")), t(Some("b"))), (0, 1));
        assert_eq!(kind(&mut v, with(None), t(Some("b"))), (1, 0));
        assert_eq!(kind(&mut v, with(Some("a")), t(None)), (1, 0));
    }

    fn plan_at(
        v: &mut Verifier,
        state: RemoteState,
        failure: Option<FailKind>,
        now: Instant,
    ) -> Vec<Step> {
        v.plan(
            &[unverified(1, 1, "mini", 7)],
            |_| state.clone(),
            |_| failure,
            |_| true,
            now,
        )
    }

    fn plan_one(v: &mut Verifier, state: RemoteState, configured: bool) -> Vec<Step> {
        let failure = matches!(state, RemoteState::Failed(_)).then_some(FailKind::Unreachable);
        v.plan(
            &[unverified(1, 1, "mini", 7)],
            |_| state.clone(),
            |_| failure,
            |_| configured,
            Instant::now(),
        )
    }

    #[test]
    fn a_remote_on_another_protocol_is_a_mismatch_never_gone() {
        let mut v = Verifier::default();
        let failed = RemoteState::Failed("incompatible remux".into());
        assert_eq!(
            plan_at(&mut v, failed.clone(), Some(FailKind::Skew), Instant::now()),
            vec![Step::Mismatch("mini".into())]
        );
        for _ in 0..3 {
            assert!(
                plan_at(&mut v, failed.clone(), Some(FailKind::Skew), Instant::now()).is_empty()
            );
        }
    }

    #[test]
    fn a_lost_remote_is_redialled_once_then_unreachable() {
        let mut v = Verifier::default();
        let lost = RemoteState::Failed("connection lost".into());
        assert_eq!(
            plan_at(&mut v, lost.clone(), Some(FailKind::Lost), Instant::now()),
            vec![Step::Redial("mini".into())]
        );
        assert_eq!(
            plan_at(&mut v, lost, Some(FailKind::Lost), Instant::now()),
            vec![Step::Unreachable("mini".into())]
        );
    }

    #[test]
    fn a_silent_remote_is_asked_again_then_abandoned() {
        let mut v = Verifier::default();
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let c = RemoteState::Connected;
        assert_eq!(
            plan_at(&mut v, c.clone(), None, t0),
            vec![Step::AskTree("mini".into())]
        );
        assert_eq!(v.next_deadline(), Some(t0 + TREE_WAIT));
        assert!(plan_at(&mut v, c.clone(), None, at(14)).is_empty());
        assert_eq!(
            plan_at(&mut v, c.clone(), None, at(15)),
            vec![Step::AskTree("mini".into())]
        );
        assert!(plan_at(&mut v, c.clone(), None, at(29)).is_empty());
        assert_eq!(
            plan_at(&mut v, c, None, at(30)),
            vec![Step::Abandon("mini".into())]
        );
        assert_eq!(v.next_deadline(), None);
    }

    #[test]
    fn a_request_for_a_remote_with_nothing_left_to_check_is_forgotten() {
        let mut v = Verifier::default();
        plan_at(&mut v, RemoteState::Connected, None, Instant::now());
        assert!(v.next_deadline().is_some());
        v.plan(
            &[],
            |_| RemoteState::Connected,
            |_| None,
            |_| true,
            Instant::now(),
        );
        assert_eq!(v.next_deadline(), None);
    }

    #[test]
    fn a_connected_remote_is_asked_for_its_tree_once() {
        let mut v = Verifier::default();
        assert_eq!(
            plan_one(&mut v, RemoteState::Connected, true),
            vec![Step::AskTree("mini".into())]
        );
        assert!(plan_one(&mut v, RemoteState::Connected, true).is_empty());
        v.verdict("mini", &[], &tree(&[], &[]));
        assert_eq!(
            plan_one(&mut v, RemoteState::Connected, true),
            vec![Step::AskTree("mini".into())]
        );
    }

    #[test]
    fn a_closed_connection_lets_the_tree_be_asked_for_again() {
        let mut v = Verifier::default();
        plan_one(&mut v, RemoteState::Connected, true);
        v.connection_closed("mini");
        assert_eq!(
            plan_one(&mut v, RemoteState::Connected, true),
            vec![Step::AskTree("mini".into())]
        );
    }

    #[test]
    fn an_idle_configured_remote_is_dialled_once_then_unreachable() {
        let mut v = Verifier::default();
        assert_eq!(
            plan_one(&mut v, RemoteState::NotConnected, true),
            vec![Step::Dial("mini".into())]
        );
        assert!(plan_one(&mut v, RemoteState::Connecting, true).is_empty());
        assert_eq!(
            plan_one(&mut v, RemoteState::NotConnected, true),
            vec![Step::Unreachable("mini".into())]
        );
    }

    #[test]
    fn a_failed_or_unconfigured_remote_is_unreachable() {
        let mut v = Verifier::default();
        assert_eq!(
            plan_one(&mut v, RemoteState::Failed("refused".into()), true),
            vec![Step::Unreachable("mini".into())]
        );
        assert_eq!(
            plan_one(&mut v, RemoteState::NotConnected, false),
            vec![Step::Unreachable("mini".into())]
        );
    }

    #[test]
    fn a_remote_the_user_disconnected_is_left_alone() {
        let mut v = Verifier::default();
        assert!(plan_one(&mut v, RemoteState::Disconnected, true).is_empty());
        assert!(plan_one(&mut v, RemoteState::Disconnected, true).is_empty());
    }

    #[test]
    fn a_dormant_cell_never_causes_a_step() {
        let mut v = Verifier::default();
        let cells = [cell(1, 1, "mini", 7, CellPending::Dormant)];
        for state in [
            RemoteState::NotConnected,
            RemoteState::Failed("x".into()),
            RemoteState::Connected,
        ] {
            assert!(v
                .plan(
                    &cells,
                    |_| state.clone(),
                    |_| None,
                    |_| true,
                    Instant::now()
                )
                .is_empty());
        }
        assert!(v.unreachable("mini", &cells).is_empty());
    }

    #[test]
    fn each_remote_gets_its_own_step() {
        let mut v = Verifier::default();
        let cells = [unverified(1, 1, "a", 7), unverified(2, 1, "b", 7)];
        let steps = v.plan(
            &cells,
            |r| {
                if r == "a" {
                    RemoteState::Connected
                } else {
                    RemoteState::Failed("x".into())
                }
            },
            |_| None,
            |_| true,
            Instant::now(),
        );
        assert_eq!(
            steps,
            vec![Step::AskTree("a".into()), Step::Unreachable("b".into())]
        );
    }

    #[test]
    fn a_tree_sorts_cells_into_live_dormant_and_gone_per_view() {
        let mut v = Verifier::default();
        let cells = [
            unverified(1, 1, "mini", 7),
            unverified(1, 2, "mini", 8),
            unverified(1, 3, "mini", 9),
            unverified(2, 1, "mini", 7),
            unverified(2, 2, "other", 9),
        ];
        let got = v.verdict("mini", &cells, &tree(&[7], &[8]));
        assert_eq!(
            got,
            vec![
                Verdict {
                    view: 1,
                    live: vec![1],
                    dormant: vec![2],
                    gone: vec![3]
                },
                Verdict {
                    view: 2,
                    live: vec![1],
                    ..Verdict::default()
                },
            ]
        );
    }

    #[test]
    fn a_pane_in_both_sets_is_live() {
        let mut v = Verifier::default();
        let got = v.verdict("mini", &[unverified(1, 1, "mini", 7)], &tree(&[7], &[7]));
        assert_eq!(got[0].live, vec![1]);
    }

    #[test]
    fn a_still_dormant_cell_yields_no_message() {
        let mut v = Verifier::default();
        let cells = [cell(1, 1, "mini", 7, CellPending::Dormant)];
        assert!(v.verdict("mini", &cells, &tree(&[], &[7])).is_empty());
        assert_eq!(v.verdict("mini", &cells, &tree(&[7], &[]))[0].live, vec![1]);
        assert_eq!(v.verdict("mini", &cells, &tree(&[], &[]))[0].gone, vec![1]);
    }

    #[test]
    fn unreachable_gives_gone_for_the_unverified_cells_only() {
        let v = Verifier::default();
        let cells = [
            unverified(1, 1, "mini", 7),
            cell(1, 2, "mini", 8, CellPending::Dormant),
            unverified(1, 3, "other", 9),
        ];
        assert_eq!(
            v.unreachable("mini", &cells),
            vec![Verdict {
                view: 1,
                gone: vec![1],
                ..Verdict::default()
            }]
        );
    }

    fn info(cells: Vec<(ConnDescriptor, Option<CellPending>)>) -> ViewInfo {
        ViewInfo {
            id: 1,
            name: "V".into(),
            cells: cells
                .into_iter()
                .enumerate()
                .map(|(i, (conn, pending))| CellInfo {
                    id: i as CellId + 1,
                    conn,
                    pane_id: 3,
                    pending,
                    origin: None,
                })
                .collect(),
            layout: Default::default(),
            custom_tree: None,
            focused: 0,
            zoomed: false,
            zoom_mode: Default::default(),
            float_pct: (90, 90),
        }
    }

    #[test]
    fn only_a_view_of_unverified_cells_is_hidden() {
        let remote = || ConnDescriptor::Remote("mini".into());
        assert!(is_shown(&info(vec![])));
        assert!(!is_shown(&info(vec![
            (remote(), Some(CellPending::Unverified)),
            (remote(), Some(CellPending::Unverified)),
        ])));
        assert!(is_shown(&info(vec![
            (remote(), Some(CellPending::Unverified)),
            (remote(), Some(CellPending::Dormant)),
        ])));
        assert!(is_shown(&info(vec![
            (remote(), Some(CellPending::Unverified)),
            (ConnDescriptor::Local, None),
        ])));
    }

    #[test]
    fn pending_remote_cells_skips_local_and_resolved_cells() {
        let remote = || ConnDescriptor::Remote("mini".into());
        let got = pending_remote_cells(&[info(vec![
            (ConnDescriptor::Local, Some(CellPending::Dormant)),
            (remote(), None),
            (remote(), Some(CellPending::Unverified)),
        ])]);
        assert_eq!(got, vec![unverified(1, 3, "mini", 3)]);
    }
}
