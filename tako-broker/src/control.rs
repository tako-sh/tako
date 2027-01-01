//! Low-volume desired state. Each durable update replaces one redb record
//! containing the applied snapshot, election state and uncommitted suffix.
//! A process must stop on a storage error before delivering any messages.
use crate::{PeerMap, Result, rollout};
use protobuf::Message as Proto;
use raft::eraftpb::{
    ConfChangeSingle, ConfChangeType, ConfChangeV2, ConfState, Entry, EntryType, HardState,
    Message, Snapshot,
};
use raft::{Config, RawNode, StateRole, Storage, storage::MemStorage};
use redb::{Database, ReadableDatabase, ReadableTable, TableDefinition};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::Path};

const STATE: TableDefinition<u64, &[u8]> = TableDefinition::new("placement_v0");

/// Stable within a network. The ID is independent of the leader, physical
/// hosts and generations. Neither a port nor a secret is a broker identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub(crate) struct BrokerId(pub u16);

pub(crate) const PRIMARY: BrokerId = BrokerId(0);
type Placements = BTreeMap<BrokerId, Placement>;

#[derive(Serialize, Deserialize)]
enum Change {
    Database(crate::database::Claim),
    Decision(crate::Decision),
    Rollout(rollout::State),
    Placement {
        broker: BrokerId,
        placement: Placement,
    },
}

#[derive(Default, Serialize, Deserialize)]
struct State {
    placements: Placements,
    databases: crate::database::Claims,
    decisions: crate::decisions::Decisions,
    rollout: rollout::State,
}

#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Placement {
    pub source: u64,
    pub hosts: Vec<u64>,
    pub generation: u64,
    pub phase: Phase,
    pub retiring: Vec<u64>,
    pub revision: u64,
    pub raft_index: u64,
    // Never return these through the management API.
    pub(crate) token: String,
    pub(crate) route_key: String,
    // Until the source confirms both new JetStream peers, this is still
    // the one writable generation, including after a controller restart.
    pub(crate) source_token: Option<String>,
}

impl Placement {
    pub(crate) fn serving_source(&self) -> Option<Self> {
        let token = self.source_token.clone()?;
        Some(Self {
            generation: self.generation - 1,
            phase: Phase::Serving,
            hosts: vec![self.source],
            token,
            source_token: None,
            retiring: vec![],
            ..self.clone()
        })
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    #[default]
    Absent,
    Starting,
    Expanding,
    Serving,
}

#[derive(Serialize, Deserialize)]
struct Durable {
    network: String,
    id: u64,
    // Local boot ordering for advisory reports. This never enters a Raft snapshot.
    report_epoch: u32,
    hard: Vec<u8>,
    #[serde(with = "crate::binary")]
    snapshot: Vec<u8>,
    suffix: Vec<Vec<u8>>,
}

pub struct Controller {
    network: String,
    db: Database,
    node: RawNode<MemStorage>,
    state: State,
    applied: u64,
    report_epoch: u32,
}

impl Controller {
    /// Only the original network seed may initialize an empty voter set.
    /// Every joiner starts without a vote and learns from the existing log.
    pub fn open(root: &Path, network: &str, id: u64, bootstrap: bool) -> Result<Self> {
        let path = root.join("state.redb");
        // Eligibility to found a network is consumed once. A missing log after
        // bootstrap must never reset the term or grant this identity a vote.
        // The seal belongs to the network identity, outside the broker's
        // replaceable storage directory.
        let seal = root.with_added_extension("initialized");
        let initialized = seal.try_exists()?;
        if initialized && !path.is_file() {
            return Err("missing Raft state. Restore the log or replace this identity".into());
        }
        std::fs::create_dir_all(root)?;
        let db = Database::create(&path)?;
        let read = db.begin_read()?;
        let prior = if read
            .list_tables()?
            .any(|t| redb::TableHandle::name(&t) == "placement_v0")
        {
            let table = read.open_table(STATE)?;
            let row = table.get(0)?.ok_or("missing placement state")?;
            Some(serde_json::from_slice::<Durable>(row.value())?)
        } else {
            None
        };
        drop(read);
        let storage = MemStorage::new();
        let mut applied = 0;
        let mut state = State::default();
        let mut report_epoch = 1;
        if let Some(d) = prior {
            if d.network != network || d.id != id {
                return Err("broker state belongs to another server".into());
            }
            report_epoch = d
                .report_epoch
                .checked_add(1)
                .ok_or("release report epochs exhausted")?;
            let snap = Snapshot::parse_from_bytes(&d.snapshot)?;
            applied = snap.get_metadata().index;
            state = serde_json::from_slice(snap.get_data())?;
            let mut w = storage.wl();
            if applied > 0 {
                w.apply_snapshot(snap)?;
            } else {
                w.set_conf_state(snap.get_metadata().get_conf_state().clone());
            }
            w.set_hardstate(HardState::parse_from_bytes(&d.hard)?);
            let entries = d
                .suffix
                .iter()
                .map(|e| Entry::parse_from_bytes(e))
                .collect::<std::result::Result<Vec<_>, _>>()?;
            w.append(&entries)?;
        } else if initialized {
            return Err("missing Raft state. Restore the log or replace this identity".into());
        } else if bootstrap {
            let mut seed = Snapshot::default();
            seed.mut_metadata().index = 1;
            seed.mut_metadata().term = 1;
            seed.mut_metadata()
                .set_conf_state(ConfState::from((vec![id], vec![])));
            storage.wl().apply_snapshot(seed)?;
            applied = 1;
        }
        let config = Config {
            id,
            applied,
            pre_vote: true,
            check_quorum: true,
            election_tick: 15,
            heartbeat_tick: 3,
            max_size_per_msg: 64 * 1024,
            max_inflight_msgs: 32,
            max_uncommitted_size: 256 * 1024,
            ..Default::default()
        };
        let node = RawNode::new(
            &config,
            storage,
            &slog::Logger::root(slog::Discard, slog::o!()),
        )?;
        let mut me = Self {
            network: network.into(),
            db,
            node,
            applied,
            state,
            report_epoch,
        };
        me.persist()?;
        if !initialized {
            std::fs::File::open(root)?.sync_all()?;
            std::fs::File::create_new(&seal)?.sync_all()?;
            std::fs::File::open(seal.parent().ok_or("missing network directory")?)?.sync_all()?;
        }
        if me.members()?.voters == [id] {
            me.node.campaign()?;
        }
        Ok(me)
    }

    pub fn members(&self) -> Result<ConfState> {
        Ok(self.node.store().initial_state()?.conf_state)
    }
    pub fn leader(&self) -> u64 {
        self.node.raft.leader_id
    }
    pub(crate) fn applied(&self) -> u64 {
        self.applied
    }
    pub fn is_leader(&self) -> bool {
        self.node.raft.state == StateRole::Leader
    }
    pub(crate) fn placement(&self, broker: BrokerId) -> Placement {
        self.state
            .placements
            .get(&broker)
            .cloned()
            .unwrap_or_default()
    }
    pub(crate) fn databases(&self) -> &crate::database::Claims {
        &self.state.databases
    }

    pub(crate) fn decisions(&self) -> &crate::decisions::Decisions {
        &self.state.decisions
    }

    pub(crate) fn decide(&mut self, from: u64, request: crate::Decision) -> Result<()> {
        if !self.idle() || self.decisions().confirmed(&request)? {
            return Ok(());
        }
        let members = self.members()?;
        if !members.voters.contains(&from) && !members.learners.contains(&from) {
            return Ok(());
        }
        self.decisions().validate_next(&request)?;
        if let crate::Decision::Retire(target) = request {
            // The CLI preflight is advisory. Recheck the actual configuration
            // at the point where only one removal can enter the log.
            let surviving = |id: &&u64| {
                **id != target
                    && members.voters.contains(id)
                    && (**id == self.node.raft.id
                        || self
                            .node
                            .raft
                            .prs()
                            .get(**id)
                            .is_some_and(|p| p.recent_active && p.matched >= self.applied))
            };
            // A granted update may take a voter offline at any point. A lost
            // owner can itself be retired, but never spend two voters at once.
            let turn = self.state.rollout.owner();
            if turn.is_some_and(|owner| {
                owner != target
                    || self.node.raft.prs().get(owner).is_some_and(|progress| {
                        progress.recent_active || owner == self.node.raft.id
                    })
            }) || !members.voters_outgoing.is_empty()
                || !(members.voters.contains(&target) || members.learners.contains(&target))
                || members.voters.iter().filter(surviving).count() <= members.voters.len() / 2
                || self.state.placements.values().any(|p| {
                    // After the voter change, JetStream still has to copy
                    // every stream. Only the failed replacement itself can
                    // be exchanged while the two original replicas repair.
                    (p.phase == Phase::Expanding && p.source == target)
                        || (p.hosts.contains(&target)
                            && (p.hosts.iter().filter(surviving).count() <= p.hosts.len() / 2
                                || (!p.retiring.is_empty()
                                    && (p.phase == Phase::Expanding || p.source != target))))
                })
            {
                return Ok(());
            }
        }
        self.node
            .propose(vec![], serde_json::to_vec(&Change::Decision(request))?)?;
        Ok(())
    }

    pub(crate) fn reserve_database(
        &mut self,
        server: u64,
        request: crate::database::Reservation,
    ) -> Result<()> {
        if !self.idle() {
            return Ok(());
        }
        let members = self.members()?;
        if !members.voters.contains(&server) && !members.learners.contains(&server) {
            return Ok(());
        }
        if self
            .decisions()
            .deleted
            .get(&request.name)
            .is_some_and(|&r| r > request.vacant_revision)
        {
            return Ok(());
        }
        if let Some(claim) = request.decide(&self.state.databases, server)? {
            self.node
                .propose(vec![], serde_json::to_vec(&Change::Database(claim))?)?;
        }
        Ok(())
    }

    pub(crate) fn report_epoch(&self) -> u32 {
        self.report_epoch
    }

    pub(crate) fn rollout_view(&self, peers: &PeerMap) -> Result<rollout::View> {
        let conf = self.members()?;
        let stable = self.decisions().retiring.is_none()
            && self.leader() != 0
            && !self.node.raft.has_pending_conf()
            && conf.voters_outgoing.is_empty()
            && conf.learners_next.is_empty()
            && matches!(conf.voters.len(), 1 | 3)
            && (peers.len() < 3 || conf.voters.len() == 3)
            && conf.voters.len() + conf.learners.len() == peers.len()
            && conf
                .voters
                .iter()
                .chain(&conf.learners)
                .all(|id| peers.contains_key(id))
            && self.state.placements.values().all(|p| {
                p.phase == Phase::Serving
                    && p.retiring.is_empty()
                    && p.hosts.iter().all(|id| peers.contains_key(id))
            });
        Ok(self
            .state
            .rollout
            .view(self.node.raft.id, self.node.raft.term, peers, stable))
    }

    pub(crate) fn rollout_report(
        &mut self,
        votes: &mut rollout::Votes,
        peers: &PeerMap,
        from: u64,
        report: rollout::Report,
    ) -> Result<()> {
        if !self.idle() {
            return Ok(());
        }
        let view = self.rollout_view(peers)?;
        if let Some(next) = votes.transition(view, peers, from, report, std::time::Instant::now()) {
            self.node
                .propose(vec![], serde_json::to_vec(&Change::Rollout(next))?)?;
        }
        Ok(())
    }

    pub fn tick(&mut self) {
        self.node.tick();
    }
    pub fn receive(&mut self, m: Message) -> Result<()> {
        if m.to != self.node.raft.id || m.from == m.to || m.from == 0 {
            return Err("incorrect Raft destination".into());
        }
        // Only typed, authenticated controller requests can propose state
        // changes. Peer Raft transport is for consensus messages only.
        if m.get_msg_type() == raft::eraftpb::MessageType::MsgPropose {
            return Err("peer proposals must go through the controller".into());
        }
        self.node.step(m)?;
        Ok(())
    }
    pub fn report_snapshot(&mut self, to: u64, ok: bool) {
        self.node.report_snapshot(
            to,
            if ok {
                raft::SnapshotStatus::Finish
            } else {
                raft::SnapshotStatus::Failure
            },
        );
    }
    pub fn unreachable(&mut self, to: u64) {
        self.node.report_unreachable(to);
    }
    fn idle(&self) -> bool {
        self.is_leader()
            && self.applied == self.node.raft.raft_log.last_index()
            && !self.node.raft.has_pending_conf()
    }
    /// A new server catches up as a learner first. Promote a pair together
    /// through Raft joint consensus. Adding a second voter alone reduces availability.
    pub fn reconcile(
        &mut self,
        servers: &[u64],
        revoked: &std::collections::BTreeSet<u64>,
    ) -> Result<()> {
        if !self.idle() {
            return Ok(());
        }
        let conf = self.members()?;
        if !conf.voters_outgoing.is_empty() {
            return Ok(());
        }
        for &id in servers {
            if !conf.voters.contains(&id) && !conf.learners.contains(&id) {
                let mut change = ConfChangeV2::default();
                change.mut_changes().push(ConfChangeSingle {
                    node_id: id,
                    change_type: ConfChangeType::AddLearnerNode,
                    ..Default::default()
                });
                self.node.propose_conf_change(vec![], change)?;
                return Ok(());
            }
        }
        let mut eligible: Vec<_> = conf
            .learners
            .iter()
            .copied()
            .filter(|id| {
                servers.contains(id)
                    && !revoked.contains(id)
                    && self.decisions().retiring != Some(*id)
                    && self
                        .node
                        .raft
                        .prs()
                        .get(*id)
                        .is_some_and(|p| p.matched >= self.applied && p.recent_active)
            })
            .collect();
        eligible.sort_unstable();
        let retired = |id: &&u64| revoked.contains(id) && !servers.contains(id);
        let mut change = ConfChangeV2::default();
        let mut add = |node_id, change_type| {
            change.mut_changes().push(ConfChangeSingle {
                node_id,
                change_type,
                ..Default::default()
            })
        };
        if let Some(&id) = conf.learners.iter().find(retired) {
            add(id, ConfChangeType::RemoveNode);
        } else if conf.voters.len() == 1 && eligible.len() >= 2 {
            for &id in &eligible[..2] {
                add(id, ConfChangeType::AddNode);
            }
        } else if conf.voters.len() == 3
            && let Some(&old) = conf.voters.iter().find(retired)
            && let Some(&new) = eligible.first()
            && self
                .state
                .placements
                .values()
                // Do not retire the last authoritative copy during migration.
                // A failed target or repair coordinator is replaceable.
                .all(|p| {
                    p.hosts.len() == 3
                        && !(p.phase == Phase::Expanding && p.source == old)
                        && p.hosts.iter().all(|host| conf.voters.contains(host))
                })
        {
            // Joint consensus requires both old and new majorities. Never
            // shrink a live three-voter group on a reachability observation.
            add(new, ConfChangeType::AddNode);
            add(old, ConfChangeType::RemoveNode);
        } else {
            return Ok(());
        }
        self.node.propose_conf_change(vec![], change)?;
        Ok(())
    }

    pub(crate) fn create(&mut self, broker: BrokerId) -> Result<()> {
        if self.state.placements.contains_key(&broker) {
            return Ok(());
        }
        let mut hosts = self.members()?.voters;
        hosts.sort_unstable();
        if !matches!(hosts.len(), 1 | 3) {
            return Err("control membership changing".into());
        }
        let source = self.node.raft.id;
        let mut keys = [0u8; 64];
        getrandom::fill(&mut keys).map_err(|e| e.to_string())?;
        self.propose(
            broker,
            Placement {
                source,
                hosts,
                generation: 1,
                phase: Phase::Starting,
                retiring: vec![],
                revision: 1,
                raft_index: 0,
                token: hex::encode(&keys[..32]),
                route_key: hex::encode(&keys[32..]),
                source_token: None,
            },
        )
    }

    pub(crate) fn expand(&mut self, broker: BrokerId) -> Result<()> {
        let mut p = self.placement(broker);
        let conf = self.members()?;
        if conf.voters.len() != 3 || !conf.voters_outgoing.is_empty() {
            return Ok(());
        }
        if p.hosts.len() == 3 {
            if let Some(&old) = p.hosts.iter().find(|h| !conf.voters.contains(h))
                && let Some(&new) = conf.voters.iter().find(|h| !p.hosts.contains(h))
            {
                p.hosts = conf.voters;
                p.hosts.sort_unstable();
                if p.phase != Phase::Expanding {
                    p.source = new;
                }
                p.revision += 1;
                p.retiring.push(old);
                return self.propose(broker, p);
            }
            return Ok(());
        }
        if p.phase != Phase::Serving || !conf.voters.contains(&p.source) {
            return Ok(());
        }
        p.hosts = conf.voters;
        p.hosts.sort_unstable();
        p.generation += 1;
        p.revision += 1;
        // Clients from the old generation must never reconnect to the
        // target before every stream has been restored and verified.
        let mut token = [0u8; 32];
        getrandom::fill(&mut token).map_err(|e| e.to_string())?;
        p.source_token = Some(std::mem::replace(&mut p.token, hex::encode(token)));
        p.phase = Phase::Expanding;
        self.propose(broker, p)
    }

    pub(crate) fn activate(&mut self, broker: BrokerId, source: u64, revision: u64) -> Result<()> {
        let mut p = self.placement(broker);
        if p.revision != revision
            || p.source != source
            || (p.retiring.is_empty() && !matches!(p.phase, Phase::Starting | Phase::Expanding))
        {
            return Ok(());
        }
        if p.source_token.take().is_some() {
            // A preflight acknowledgement cannot also publish the migration.
            p.revision += 1;
        } else {
            p.retiring.clear();
            p.phase = Phase::Serving;
        }
        self.propose(broker, p)
    }

    fn propose(&mut self, broker: BrokerId, placement: Placement) -> Result<()> {
        if !self.idle() {
            return Err("placement change pending or no leader".into());
        }
        self.node.propose(
            vec![],
            serde_json::to_vec(&Change::Placement { broker, placement })?,
        )?;
        Ok(())
    }

    fn apply(&mut self, entries: Vec<Entry>) -> Result<()> {
        for e in entries {
            if e.index != self.applied + 1 {
                return Err("control log gap".into());
            }
            if !e.data.is_empty() {
                match e.get_entry_type() {
                    EntryType::EntryNormal => match serde_json::from_slice(&e.data)? {
                        Change::Decision(request) => {
                            self.state
                                .decisions
                                .apply(request, &mut self.state.databases, e.index);
                        }
                        Change::Database(claim) => {
                            self.state
                                .databases
                                .insert(claim.reservation.name.clone(), claim);
                        }
                        Change::Rollout(next) => self.state.rollout.commit(next, e.index),
                        Change::Placement {
                            broker,
                            mut placement,
                        } => {
                            placement.raft_index = e.index;
                            self.state.placements.insert(broker, placement);
                        }
                    },
                    EntryType::EntryConfChangeV2 => {
                        let change = ConfChangeV2::parse_from_bytes(&e.data)?;
                        let conf = self.node.apply_conf_change(&change)?;
                        for member in change.get_changes() {
                            if member.get_change_type() == ConfChangeType::RemoveNode {
                                if self.state.decisions.retiring == Some(member.node_id) {
                                    self.state.decisions.retiring = None;
                                }
                                self.state.rollout.removed(member.node_id, e.index);
                                // Never expire a create on a timeout. A committed
                                // removal permanently retires this identity.
                                self.state
                                    .databases
                                    .retain(|_, claim| claim.server != member.node_id);
                            }
                        }
                        self.node.store().wl().set_conf_state(conf);
                    }
                    _ => return Err("unexpected control entry".into()),
                }
            } else if e.get_entry_type() == EntryType::EntryConfChangeV2 {
                let conf = self.node.apply_conf_change(&ConfChangeV2::default())?;
                self.node.store().wl().set_conf_state(conf);
            }
            self.applied = e.index;
        }
        Ok(())
    }

    fn persist(&self) -> Result<()> {
        let store = self.node.store();
        let state = store.initial_state()?;
        let mut snap = Snapshot::default();
        snap.mut_metadata().index = self.applied;
        if self.applied != 0 {
            snap.mut_metadata().term = store.term(self.applied)?;
        }
        snap.mut_metadata().set_conf_state(state.conf_state);
        snap.data = serde_json::to_vec(&self.state)?.into();
        let entries = if store.last_index()? > self.applied {
            store.entries(
                self.applied + 1,
                store.last_index()? + 1,
                None,
                raft::GetEntriesContext::empty(false),
            )?
        } else {
            vec![]
        };
        let d = Durable {
            network: self.network.clone(),
            id: self.node.raft.id,
            report_epoch: self.report_epoch,
            hard: state.hard_state.write_to_bytes()?,
            snapshot: snap.write_to_bytes()?,
            suffix: entries
                .iter()
                .map(Proto::write_to_bytes)
                .collect::<std::result::Result<_, _>>()?,
        };
        let bytes = serde_json::to_vec(&d)?;
        let tx = self.db.begin_write()?;
        tx.open_table(STATE)?.insert(0, bytes.as_slice())?;
        tx.commit()?;
        Ok(())
    }

    /// All outbound messages stay buffered until both normal Ready and
    /// LightReady changes have been durably committed. No heartbeat disk writes.
    pub fn ready(&mut self) -> Result<Vec<Message>> {
        let mut out = vec![];
        while self.node.has_ready() {
            let mut r = self.node.ready();
            let mut dirty =
                r.hs().is_some() || !r.entries().is_empty() || !r.committed_entries().is_empty();
            if !r.snapshot().is_empty() {
                dirty = true;
                self.applied = r.snapshot().get_metadata().index;
                self.state = serde_json::from_slice(r.snapshot().get_data())?;
                self.node
                    .store()
                    .wl()
                    .apply_snapshot(r.snapshot().clone())?;
            }
            if !r.entries().is_empty() {
                self.node.store().wl().append(r.entries())?;
            }
            if let Some(hs) = r.hs() {
                self.node.store().wl().set_hardstate(hs.clone());
            }
            out.extend(r.take_messages());
            out.extend(r.take_persisted_messages());
            self.apply(r.take_committed_entries())?;
            let mut light = self.node.advance_append(r);
            if let Some(commit) = light.commit_index() {
                self.node.store().wl().mut_hard_state().commit = commit;
                dirty = true;
            }
            out.extend(light.take_messages());
            let applied = light.take_committed_entries();
            dirty |= !applied.is_empty();
            self.apply(applied)?;
            self.node.advance_apply_to(self.applied);
            if dirty {
                self.persist()?;
                if self.applied > self.node.store().first_index()? + 128 {
                    self.node.store().wl().compact(self.applied)?;
                }
            }
        }
        // MemStorage generates the snapshot header. If another entry was
        // applied in this Ready batch, retry with a fresh header instead
        // of sending state from a different index or stopping the group.
        out.retain(|m| {
            if m.has_snapshot() && m.get_snapshot().get_metadata().index != self.applied {
                self.report_snapshot(m.to, false);
                return false;
            }
            true
        });
        for m in &mut out {
            if m.has_snapshot() {
                m.mut_snapshot().data = serde_json::to_vec(&self.state)?.into();
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    type Nodes = BTreeMap<u64, Controller>;
    fn tick(nodes: &mut Nodes) {
        let ids = nodes.keys().copied().collect::<Vec<_>>();
        let mut msgs = vec![];
        for n in nodes.values_mut() {
            n.tick();
            n.reconcile(&ids, &Default::default()).unwrap();
            msgs.extend(n.ready().unwrap());
        }
        for msg in msgs {
            if let Some(dst) = nodes.get_mut(&msg.to) {
                dst.receive(msg).unwrap();
            }
        }
    }
    #[test]
    fn competing_retirements_and_destinations_have_one_durable_winner() {
        use crate::{Decision::Retire, decisions::storage};
        let destination = storage(1);
        let dir = tempfile::tempdir().unwrap();
        let open = || -> Nodes {
            (1..=3)
                .map(|id| {
                    (
                        id,
                        Controller::open(&dir.path().join(id.to_string()), "test", id, id == 1)
                            .unwrap(),
                    )
                })
                .collect()
        };
        let mut nodes = open();
        for _ in 0..70 {
            tick(&mut nodes);
        }
        for (first, second) in [(Retire(2), Retire(3)), (destination.clone(), storage(2))] {
            let leader = nodes[&1].leader();
            let node = nodes.get_mut(&leader).unwrap();
            node.decide(1, first.clone()).unwrap();
            node.decide(2, second.clone()).unwrap();
            // A proposal or a transport receipt cannot authorize publication.
            assert!(!node.decisions().confirmed(&first).unwrap());
            for _ in 0..25 {
                tick(&mut nodes);
            }
            for node in nodes.values() {
                assert!(node.decisions().confirmed(&first).unwrap());
                assert!(node.decisions().confirmed(&second).is_err());
            }
        }
        drop(nodes);
        let mut nodes = open();
        for _ in 0..70 {
            tick(&mut nodes);
        }
        let leader = nodes[&1].leader();
        let node = nodes.get_mut(&leader).unwrap();
        assert!(node.decide(1, Retire(3)).is_err());
        assert!(node.decide(1, storage(2)).is_err());
        node.decide(1, destination.clone()).unwrap();
        assert!(node.decisions().confirmed(&destination).unwrap());
        assert!(node.decisions().confirmed(&Retire(2)).unwrap());
    }

    #[test]
    fn cannot_retire_the_only_voter_and_a_removed_learner_releases_the_slot() {
        use crate::Decision::Retire;
        let dir = tempfile::tempdir().unwrap();
        let mut nodes: Nodes = (1..=2)
            .map(|id| {
                (
                    id,
                    Controller::open(&dir.path().join(id.to_string()), "test", id, id == 1)
                        .unwrap(),
                )
            })
            .collect();
        for _ in 0..40 {
            tick(&mut nodes);
        }
        let node = nodes.get_mut(&1).unwrap();
        node.decide(2, Retire(1)).unwrap();
        node.ready().unwrap();
        assert!(!node.decisions().confirmed(&Retire(1)).unwrap());
        node.decide(1, Retire(2)).unwrap();
        node.ready().unwrap();
        assert!(node.decisions().confirmed(&Retire(2)).unwrap());
        node.reconcile(&[1], &[2].into()).unwrap();
        node.ready().unwrap();
        assert!(node.decisions().retiring.is_none());
    }

    #[test]
    fn concurrent_database_creates_share_one_winner_across_restart_and_recreate() {
        let dir = tempfile::tempdir().unwrap();
        let open = |id: u64| {
            Controller::open(&dir.path().join(id.to_string()), "test", id, id == 1).unwrap()
        };
        let mut nodes: Nodes = (1..=3).map(|id| (id, open(id))).collect();
        let request = |byte: u8, vacant_revision| crate::database::Reservation {
            name: "shop".into(),
            generation: hex::encode([byte; 16]),
            nonce: [byte; 16],
            engine: tako_core::DatabaseEngine::Sql,
            vacant_revision,
        };
        for _ in 0..70 {
            tick(&mut nodes);
        }
        let leader = nodes[&1].leader();
        nodes
            .get_mut(&leader)
            .unwrap()
            .reserve_database(2, request(1, 0))
            .unwrap();
        nodes
            .get_mut(&leader)
            .unwrap()
            .reserve_database(3, request(2, 0))
            .unwrap();
        assert!(nodes[&leader].databases().is_empty());
        for _ in 0..20 {
            tick(&mut nodes);
        }
        drop(nodes);
        let mut nodes: Nodes = (1..=3).map(|id| (id, open(id))).collect();
        for _ in 0..70 {
            tick(&mut nodes);
        }
        for (server, byte, revision, winner) in
            [(3, 2, 0, 1), (2, 3, 0, 1), (3, 4, 2, 4), (2, 5, 0, 4)]
        {
            let leader = nodes[&1].leader();
            nodes
                .get_mut(&leader)
                .unwrap()
                .reserve_database(server, request(byte, revision))
                .unwrap();
            for _ in 0..20 {
                tick(&mut nodes);
            }
            for node in nodes.values() {
                assert_eq!(
                    node.databases()["shop"].reservation.generation,
                    hex::encode([winner; 16])
                );
            }
        }
    }

    #[test]
    fn only_committed_removal_releases_an_unpublished_database_name() {
        let dir = tempfile::tempdir().unwrap();
        let mut nodes: Nodes = (1..=2)
            .map(|id| {
                (
                    id,
                    Controller::open(&dir.path().join(id.to_string()), "test", id, id == 1)
                        .unwrap(),
                )
            })
            .collect();
        for _ in 0..70 {
            tick(&mut nodes);
        }
        let request = |byte| crate::database::Reservation {
            name: "shop".into(),
            generation: hex::encode([byte; 16]),
            nonce: [byte; 16],
            engine: tako_core::DatabaseEngine::Sql,
            vacant_revision: 0,
        };
        nodes
            .get_mut(&1)
            .unwrap()
            .reserve_database(2, request(1))
            .unwrap();
        for _ in 0..10 {
            tick(&mut nodes);
        }
        nodes.remove(&2);
        for _ in 0..70 {
            tick(&mut nodes);
        }
        assert_eq!(nodes[&1].databases()["shop"].server, 2);
        nodes
            .get_mut(&1)
            .unwrap()
            .reconcile(&[1], &[2].into())
            .unwrap();
        for _ in 0..10 {
            tick(&mut nodes);
        }
        nodes
            .get_mut(&1)
            .unwrap()
            .reserve_database(1, request(2))
            .unwrap();
        for _ in 0..10 {
            tick(&mut nodes);
        }
        assert_eq!(nodes[&1].databases()["shop"].server, 1);
    }

    #[test]
    fn rollout_and_removal_cannot_spend_two_voters() {
        use rollout::{Action, Attempt, Release, Votes};
        let dir = tempfile::tempdir().unwrap();
        let mut nodes: Nodes = (1..=3)
            .map(|id| {
                (
                    id,
                    Controller::open(&dir.path().join(id.to_string()), "turn", id, id == 1)
                        .unwrap(),
                )
            })
            .collect();
        let peers: PeerMap = (1..=3)
            .map(|i| (i, format!("127.0.0.{i}").parse().unwrap()))
            .collect();
        for _ in 0..70 {
            tick(&mut nodes);
        }
        let mut votes = Votes::default();
        let attempt = Attempt {
            nonce: [1; 16],
            archive: [2; 32],
            release: Release {
                version: [1, 0, 1],
                manifest: [3; 32],
            },
        };
        let leader = nodes[&1].leader();
        let mut report = |nodes: &mut Nodes, id: u64, action| {
            let vote = nodes[&id].rollout_view(&peers).unwrap().report(action);
            nodes
                .get_mut(&leader)
                .unwrap()
                .rollout_report(&mut votes, &peers, id, vote)
                .unwrap();
            for _ in 0..12 {
                tick(nodes);
            }
        };
        report(&mut nodes, 1, Action::Request(attempt));
        for id in 1..=3 {
            report(&mut nodes, id, Action::Healthy);
        }
        let view = nodes[&1].rollout_view(&peers).unwrap();
        assert!(view.turn().unwrap().granted);
        let vote = crate::Decision::Retire(3);
        nodes
            .get_mut(&leader)
            .unwrap()
            .decide(1, vote.clone())
            .unwrap();
        for _ in 0..12 {
            tick(&mut nodes);
        }
        assert!(!nodes[&leader].decisions().confirmed(&vote).unwrap());
        report(&mut nodes, 1, Action::Finish(rollout::Outcome::Cancelled));
        nodes
            .get_mut(&leader)
            .unwrap()
            .decide(1, vote.clone())
            .unwrap();
        for _ in 0..12 {
            tick(&mut nodes);
        }
        assert!(nodes[&leader].decisions().confirmed(&vote).unwrap());
        report(&mut nodes, 1, Action::Request(attempt));
        assert!(
            nodes[&leader]
                .rollout_view(&peers)
                .unwrap()
                .turn()
                .is_none()
        );
    }

    #[test]
    fn grants_require_learners_and_a_committed_majority() {
        use rollout::{Action, Attempt, Release, Votes};
        for size in 1..=3 {
            let dir = tempfile::tempdir().unwrap();
            let open = |id: u64| {
                Controller::open(&dir.path().join(id.to_string()), "test", id, id == 1).unwrap()
            };
            let peers: PeerMap = (1..=size)
                .map(|i| (i, format!("127.0.0.{i}").parse().unwrap()))
                .collect();
            let mut nodes: Nodes = peers.keys().map(|&id| (id, open(id))).collect();
            for _ in 0..70 {
                tick(&mut nodes);
            }
            let mut votes = Votes::default();
            let attempt = Attempt {
                nonce: [3; 16],
                archive: [4; 32],
                release: Release {
                    version: [1, 0, 2],
                    manifest: [5; 32],
                },
            };
            let view = |n: &Controller| n.rollout_view(&peers).unwrap();
            assert!(nodes.values().all(|n| view(n).stable));
            let leader = nodes[&1].leader();
            let request = view(&nodes[&size]).report(Action::Request(attempt));
            nodes
                .get_mut(&leader)
                .unwrap()
                .rollout_report(&mut votes, &peers, size, request)
                .unwrap();
            for _ in 0..10 {
                tick(&mut nodes);
            }
            for id in 1..=size {
                let current = view(&nodes[&id]);
                assert_eq!(current.turn().unwrap().owner, size);
                assert!(!current.turn().unwrap().granted);
                nodes
                    .get_mut(&leader)
                    .unwrap()
                    .rollout_report(&mut votes, &peers, id, current.report(Action::Healthy))
                    .unwrap();
                if id < size {
                    for _ in 0..6 {
                        tick(&mut nodes);
                    }
                    assert!(nodes.values().all(|n| !view(n).turn().unwrap().granted));
                }
            }
            if size < 3 {
                for _ in 0..12 {
                    tick(&mut nodes);
                }
                assert!(nodes.values().all(|n| view(n).turn().unwrap().granted));
            } else {
                // All voters answered, but isolate the leader before its
                // proposal reaches another voter. Even a restart must not
                // make the uncommitted grant visible to the updater.
                let mut isolated = nodes.remove(&leader).unwrap();
                assert!(!isolated.idle());
                for _ in 0..50 {
                    isolated.tick();
                    isolated.ready().unwrap();
                    assert!(!view(&isolated).turn().unwrap().granted);
                }
                assert!(!isolated.is_leader());
                drop(isolated);
                assert!(!view(&open(leader)).turn().unwrap().granted);
            }
        }
    }

    #[test]
    fn revoked_coordinator_is_replaceable_even_during_start_and_repair() {
        let d = tempfile::tempdir().unwrap();
        let open = |id: u64| {
            Controller::open(&d.path().join(id.to_string()), "sample", id, id == 1).unwrap()
        };
        let mut nodes = Nodes::from([(1, open(1)), (2, open(2)), (3, open(3))]);
        for _ in 0..90 {
            tick(&mut nodes);
        }
        let leader = *nodes.iter().find(|(_, n)| n.is_leader()).unwrap().0;
        nodes.get_mut(&leader).unwrap().create(PRIMARY).unwrap();
        for _ in 0..20 {
            tick(&mut nodes);
        }
        let mut revoked = std::collections::BTreeSet::new();
        for (failed, replacement) in [(leader, 4), (4, 5)] {
            revoked.insert(failed);
            nodes.remove(&failed);
            nodes.insert(replacement, open(replacement));
            let ids: Vec<_> = nodes.keys().copied().collect();
            for _ in 0..140 {
                for n in nodes.values_mut().filter(|n| n.is_leader()) {
                    n.reconcile(&ids, &revoked).unwrap();
                    let _ = n.expand(PRIMARY);
                }
                tick(&mut nodes);
            }
            for n in nodes.values() {
                let p = n.placement(PRIMARY);
                assert_eq!(p.source, replacement);
                assert_eq!(p.hosts, ids);
                assert_eq!(p.retiring.len(), revoked.len());
            }
        }
        let n = nodes.values_mut().find(|n| n.is_leader()).unwrap();
        n.activate(PRIMARY, 4, 2).unwrap();
        assert!(n.idle());
        n.activate(PRIMARY, 5, 3).unwrap();
        for _ in 0..20 {
            tick(&mut nodes);
        }
        assert!(
            nodes
                .values()
                .all(|n| n.placement(PRIMARY).phase == Phase::Serving)
        );
    }

    #[test]
    fn losing_the_seed_log_never_refounds_the_network() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("broker");
        let open = || Controller::open(&root, "network", 1, true);
        drop(open().unwrap());
        std::fs::remove_dir_all(&root).unwrap();
        assert!(open().is_err());
        std::fs::create_dir(&root).unwrap();
        assert!(open().is_err());
        drop(Database::create(root.join("state.redb")).unwrap());
        assert!(open().is_err());
    }

    #[test]
    fn single_to_three_failover_and_restart() {
        let d = tempfile::tempdir().unwrap();
        let open = |id: u64| {
            Controller::open(&d.path().join(id.to_string()), "sample", id, id == 1).unwrap()
        };
        let mut group = Nodes::from([(1, open(1))]);
        tick(&mut group);
        group.get_mut(&1).unwrap().create(PRIMARY).unwrap();
        tick(&mut group);
        group.get_mut(&1).unwrap().activate(PRIMARY, 1, 1).unwrap();
        tick(&mut group);
        group.insert(2, open(2));
        for _ in 0..24 {
            tick(&mut group);
        }
        assert_eq!(group[&1].members().unwrap().voters, [1]);
        assert_eq!(group[&1].members().unwrap().learners, [2]);
        group.insert(3, open(3));
        for _ in 0..50 {
            tick(&mut group);
        }
        for n in group.values() {
            let c = n.members().unwrap();
            assert_eq!(c.voters.len(), 3, "{c:?}");
            assert!(c.voters_outgoing.is_empty());
            assert_eq!(n.placement(PRIMARY).phase, Phase::Serving);
        }
        group.get_mut(&1).unwrap().expand(PRIMARY).unwrap();
        for _ in 0..12 {
            tick(&mut group);
        }
        assert_eq!(group[&2].placement(PRIMARY).phase, Phase::Expanding);
        assert_eq!(
            group[&2].placement(PRIMARY).serving_source().unwrap().hosts,
            [1]
        );
        group.get_mut(&1).unwrap().activate(PRIMARY, 1, 2).unwrap();
        for _ in 0..12 {
            tick(&mut group);
        }
        let migrating = group[&2].placement(PRIMARY);
        assert!(migrating.serving_source().is_none());
        assert_eq!(migrating.phase, Phase::Expanding);
        group.get_mut(&1).unwrap().activate(PRIMARY, 1, 2).unwrap();
        assert!(group[&1].idle());
        group.get_mut(&1).unwrap().activate(PRIMARY, 1, 3).unwrap();
        for _ in 0..12 {
            tick(&mut group);
        }
        group.remove(&1);
        for _ in 0..90 {
            tick(&mut group);
        }
        assert_eq!(group.values().filter(|n| n.is_leader()).count(), 1);
        group.insert(1, open(1));
        for _ in 0..25 {
            tick(&mut group);
        }
        assert!(
            group
                .values()
                .all(|n| n.placement(PRIMARY).phase == Phase::Serving
                    && n.placement(PRIMARY).hosts == [1, 2, 3])
        );
        group.remove(&2);
        group.remove(&3);
        for _ in 0..45 {
            tick(&mut group);
        }
        assert!(!group[&1].is_leader());
    }
}
