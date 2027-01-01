//! Automatic server updates use the network's existing Raft log. Health votes
//! are ephemeral. Only a committed grant authorizes a local, verified update.
//! The grant survives loss of the leader and never expires underneath a writer.
use crate::PeerMap;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::watch;

pub const HEALTH_CHECK_TIMEOUT: Duration = Duration::from_secs(12);
// Allow the next full, bounded probe plus its polling and transport delay.
const HEALTH_VOTE_AGE: Duration = HEALTH_CHECK_TIMEOUT.saturating_add(Duration::from_secs(4));

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Release {
    pub version: [u32; 3],
    /// Digest of the signed manifest, shared by all architectures.
    pub manifest: [u8; 32],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attempt {
    pub release: Release,
    pub archive: [u8; 32],
    pub nonce: [u8; 16],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Turn {
    pub owner: u64,
    pub attempt: Attempt,
    membership: [u8; 32],
    pub granted: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct State {
    revision: u64,
    active: Option<Turn>,
    latest: Option<Release>,
    suspended: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct View {
    state: State,
    pub local: u64,
    term: u64,
    membership: [u8; 32],
    pub stable: bool,
}

impl View {
    pub fn turn(&self) -> Option<Turn> {
        self.state.active
    }

    pub fn permits(&self, release: Release) -> bool {
        self.state.latest.is_none_or(|last| {
            release.version > last.version || (release == last && !self.state.suspended)
        })
    }

    /// A new election requires a new round of readiness reports.
    pub fn same_reservation(&self, other: &Self) -> bool {
        self.term == other.term
            && self.turn().zip(other.turn()).is_some_and(|(a, b)| {
                a.owner == b.owner && a.membership == b.membership && a.attempt == b.attempt
            })
    }

    pub fn matches_membership(&self, turn: Turn) -> bool {
        self.stable && self.membership == turn.membership
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Outcome {
    Cancelled,
    Installed,
    Failed,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub enum Action {
    Request(Attempt),
    Healthy,
    Finish(Outcome),
}

/// Transport authenticates the sending server. Never take its identity from
/// the frame. Bind replies to one election, membership and committed phase.
#[derive(Clone, Copy, Serialize, Deserialize)]
pub(crate) struct Report {
    term: u64,
    revision: u64,
    membership: [u8; 32],
    action: Action,
}

impl View {
    pub(crate) fn report(&self, action: Action) -> Report {
        Report {
            term: self.term,
            revision: self.state.revision,
            membership: self.membership,
            action,
        }
    }
}

#[derive(Clone)]
pub struct Rollouts {
    view: watch::Sender<Option<View>>,
    feedback: Arc<RwLock<Option<(Instant, Report)>>>,
}

impl Default for Rollouts {
    fn default() -> Self {
        Self {
            view: watch::channel(None).0,
            feedback: Default::default(),
        }
    }
}

impl Rollouts {
    pub fn subscribe(&self) -> watch::Receiver<Option<View>> {
        self.view.subscribe()
    }

    pub fn report(&self, view: &View, action: Action) {
        *self.feedback.write() = Some((Instant::now(), view.report(action)));
    }

    pub(crate) fn take(&self) -> Option<Report> {
        let (time, report) = self.feedback.write().take()?;
        (time.elapsed() < Duration::from_secs(2)).then_some(report)
    }

    pub(crate) fn publish(&self, view: Option<View>) {
        self.view.send_if_modified(|old| {
            if *old == view {
                return false;
            }
            if let Some(next) = view
                && next.state.revision != 0
                && old.is_none_or(|v| v.state.revision != next.state.revision)
                && (old
                    .and_then(|v| v.turn())
                    .is_some_and(|t| t.owner == next.local)
                    || next.turn().is_some_and(|t| t.owner == next.local))
            {
                let action = match next.turn().filter(|t| t.owner == next.local) {
                    Some(t) if t.granted => "granted",
                    Some(_) => "reserved",
                    None => "released",
                };
                tracing::info!(target: "tako::audit", audit = "rollout", server = next.local,
                    raft_index = next.state.revision, action, "Reconciled local update turn");
            }
            *old = view;
            true
        });
    }
}

pub(crate) fn membership(peers: &PeerMap) -> [u8; 32] {
    let mut hash = Sha256::new();
    for (id, addr) in peers {
        hash.update(id.to_be_bytes());
        hash.update(addr.to_canonical().to_string().as_bytes());
        hash.update([0]);
    }
    hash.finalize().into()
}

impl State {
    pub(crate) fn owner(&self) -> Option<u64> {
        self.active.map(|turn| turn.owner)
    }

    pub(crate) fn view(self, local: u64, term: u64, peers: &PeerMap, stable: bool) -> View {
        View {
            local,
            term,
            membership: membership(peers),
            state: self,
            stable,
        }
    }

    /// A quorum has committed removal of this explicitly revoked identity.
    /// Unknown activation outcomes fence the candidate on the surviving hosts.
    pub(crate) fn removed(&mut self, id: u64, index: u64) {
        if let Some(turn) = self.active
            && turn.owner == id
        {
            if turn.granted {
                self.latest = Some(turn.attempt.release);
                self.suspended = true;
            }
            self.active = None;
            self.revision = index;
        }
    }

    pub(crate) fn commit(&mut self, mut next: Self, index: u64) {
        if self.revision == next.revision {
            next.revision = index;
            *self = next;
        }
    }
}

#[derive(Default)]
pub(crate) struct Votes {
    epoch: (u64, u64),
    ready: BTreeMap<u64, Instant>,
}

impl Votes {
    pub(crate) fn transition(
        &mut self,
        view: View,
        peers: &PeerMap,
        from: u64,
        report: Report,
        now: Instant,
    ) -> Option<State> {
        let mut next = view.state;
        if report.term != view.term
            || report.revision != next.revision
            || !peers.contains_key(&from)
        {
            return None;
        }
        if self.epoch != (view.term, next.revision) {
            self.epoch = (view.term, next.revision);
            self.ready.clear();
        }
        match (next.active, report.action) {
            (None, Action::Request(attempt))
                if view.stable
                    && report.membership == view.membership
                    && view.permits(attempt.release) =>
            {
                next.active = Some(Turn {
                    owner: from,
                    attempt,
                    membership: view.membership,
                    granted: false,
                });
            }
            (Some(turn), Action::Healthy)
                if !turn.granted
                    && view.matches_membership(turn)
                    && report.membership == turn.membership =>
            {
                self.ready.insert(from, now);
                if !peers.keys().all(|id| {
                    self.ready
                        .get(id)
                        .is_some_and(|t| now.duration_since(*t) < HEALTH_VOTE_AGE)
                }) {
                    return None;
                }
                next.active = Some(Turn {
                    granted: true,
                    ..turn
                });
            }
            // Only the owner can relinquish its reservation, even if membership
            // changed during the update. A failure fences this exact release
            // across architectures until a newer patch or manual intervention.
            (Some(turn), Action::Finish(outcome)) if from == turn.owner => {
                if outcome != Outcome::Cancelled {
                    if !turn.granted {
                        return None;
                    }
                    next.latest = Some(turn.attempt.release);
                    next.suspended = outcome == Outcome::Failed;
                }
                next.active = None;
            }
            _ => return None,
        }
        Some(next)
    }
}

#[cfg(test)]
mod tests;
