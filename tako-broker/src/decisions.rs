//! The few signed directory changes which need a single winner *before*
//! publication. Neither credentials nor the directory itself belong in Raft.
use crate::Result;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, sync::Arc, time::Duration};
use tokio::sync::oneshot;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum Decision {
    Retire(u64),
    Storage([u8; 32]),
    Vacate { name: String, revision: u64 },
}

#[derive(Default, Serialize, Deserialize)]
pub(crate) struct Decisions {
    pub retiring: Option<u64>,
    destination: Option<[u8; 32]>,
    // Retain only a revision fence per deleted directory entry. A delayed
    // create must never consume a slot for an already deleted generation.
    pub deleted: BTreeMap<String, u64>,
}

impl Decisions {
    /// True only for an already committed decision. Retries after a lost reply
    /// never need a second write, even if the original publisher crashed.
    pub fn confirmed(&self, request: &Decision) -> Result<bool> {
        match request {
            Decision::Retire(id) => match self.retiring {
                None => Ok(false),
                Some(old) if old == *id => Ok(true),
                Some(_) => Err("finish the pending server removal and restore quorum first".into()),
            },
            Decision::Storage(destination) => match self.destination {
                None => Ok(false),
                Some(old) if old == *destination => Ok(true),
                Some(_) => {
                    Err("this network already has another object storage destination".into())
                }
            },
            Decision::Vacate { name, revision } => {
                tako_core::validate_database_name(name)?;
                if *revision == 0 {
                    return Err("invalid database deletion revision".into());
                }
                // The signed directory retains at most 10,000 records.
                if self.deleted.len() >= 10_000 && !self.deleted.contains_key(name) {
                    return Err("database directory is full".into());
                }
                Ok(self.deleted.get(name).is_some_and(|r| *r >= *revision))
            }
        }
    }

    pub fn apply(&mut self, decision: Decision, claims: &mut crate::database::Claims) {
        match decision {
            Decision::Retire(id) => self.retiring = Some(id),
            Decision::Storage(destination) => self.destination = Some(destination),
            Decision::Vacate { name, revision } => {
                if claims
                    .get(&name)
                    .is_some_and(|c| c.reservation.vacant_revision < revision)
                {
                    claims.remove(&name);
                }
                self.deleted.insert(name, revision);
            }
        }
    }
}

// The local registry has a single writer. Its request is retried on the
// existing control tick across leader changes, with no second durable queue.
struct Pending {
    decision: Decision,
    reply: oneshot::Sender<Result<()>>,
}

#[derive(Clone, Default)]
pub(crate) struct Writer(Arc<Mutex<Option<Pending>>>);

impl Writer {
    pub async fn confirm(&self, decision: Decision) -> Result<()> {
        let (reply, ack) = oneshot::channel();
        {
            let mut pending = self.0.lock();
            if pending.as_ref().is_some_and(|p| !p.reply.is_closed()) {
                return Err("another directory change is pending".into());
            }
            *pending = Some(Pending { decision, reply });
        }
        tokio::time::timeout(Duration::from_secs(5), ack)
            .await
            .map_err(|_| "could not confirm the directory change with a quorum")??
    }

    pub fn pending(&self) -> Option<Decision> {
        self.0
            .lock()
            .as_ref()
            .filter(|p| !p.reply.is_closed())
            .map(|p| p.decision.clone())
    }

    pub fn resolve(&self, state: &Decisions) {
        let mut pending = self.0.lock();
        if let Some(request) = pending.as_ref() {
            let result = match state.confirmed(&request.decision) {
                Ok(false) if !request.reply.is_closed() => return,
                result => result.map(|_| ()),
            };
            if let Some(request) = pending.take() {
                let _ = request.reply.send(result);
            }
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn competing_writers_on_different_voters_get_the_same_result() {
    use crate::{Brokers, PeerMap};
    let root = tempfile::tempdir().unwrap();
    let peers: PeerMap = (1..=3)
        .map(|i| (i, format!("127.73.41.{i}").parse().unwrap()))
        .collect();
    let nodes = [Brokers::default(), Brokers::default(), Brokers::default()];
    for (index, node) in nodes.iter().enumerate() {
        let id = index as u64 + 1;
        let members = peers.clone();
        node.start(
            root.path().join(id.to_string()),
            "directory".into(),
            id,
            members[&id],
            id == 1,
            Arc::new(move || members.clone().into()),
        )
        .unwrap();
    }
    tokio::time::timeout(Duration::from_secs(20), async {
        while !nodes.iter().all(|node| {
            let status = node.primary().status();
            status.voters.len() == 3 && !status.changing_voters && status.leader.is_some()
        }) {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap();
    for (first, second) in [
        (Decision::Storage([1; 32]), Decision::Storage([2; 32])),
        (Decision::Retire(2), Decision::Retire(3)),
    ] {
        let (a, b) = tokio::join!(
            nodes[1].confirm(first.clone()),
            nodes[2].confirm(second.clone())
        );
        assert_ne!(a.is_ok(), b.is_ok(), "{a:?}, {b:?}");
        let (accepted, refused) = if a.is_ok() {
            (first, second)
        } else {
            (second, first)
        };
        for node in &nodes {
            node.confirm(accepted.clone()).await.unwrap();
            assert!(node.confirm(refused.clone()).await.is_err());
        }
    }
    for node in nodes {
        node.stop();
    }
}

#[test]
fn deleting_one_database_frees_a_slot_in_a_full_directory() {
    use crate::database::{Claims, Reservation};
    let request = |i| Reservation {
        name: format!("db{i}"),
        vacant_revision: 0,
        generation: hex::encode([1; 16]),
        engine: tako_core::DatabaseEngine::Sql,
        nonce: [0; 16],
    };
    let mut claims = Claims::new();
    for i in 0..4096 {
        let claim = request(i).decide(&claims, 1).unwrap().unwrap();
        claims.insert(claim.reservation.name.clone(), claim);
    }
    assert!(request(4096).decide(&claims, 1).is_err());
    let mut state = Decisions::default();
    state.apply(
        Decision::Vacate {
            name: "db0".into(),
            revision: 2,
        },
        &mut claims,
    );
    assert_eq!(state.deleted["db0"], 2);
    assert!(request(4096).decide(&claims, 1).unwrap().is_some());
}
