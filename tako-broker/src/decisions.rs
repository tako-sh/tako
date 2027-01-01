//! One committed value per directory address. The network writer seals
//! credentials before submission. Extra recipient wraps can converge later.
use crate::Result;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, sync::Arc};
use tako_network::shared::{
    DATABASE_SCOPE, MAX_SHARED_BYTES, MAX_SHARED_RECORDS, RecordKind, SharedRecord,
};
use tokio::sync::oneshot;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum Decision {
    Retire(u64),
    Publish {
        record: Box<SharedRecord>,
        destination: Option<[u8; 32]>,
    },
}

#[derive(Default, Serialize, Deserialize)]
pub(crate) struct Decisions {
    pub retiring: Option<u64>,
    destination: Option<[u8; 32]>,
    pub index: u64,
    pub records: Vec<SharedRecord>,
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
            Decision::Publish {
                record,
                destination,
            } => {
                if let Some(destination) = destination
                    && self.destination.is_some_and(|old| old != *destination)
                {
                    return Err(
                        "this network already has another object storage destination".into(),
                    );
                }
                let Some(current) = self.records.iter().find(|r| r.address == record.address)
                else {
                    return Ok(false);
                };
                if current == record.as_ref() {
                    return Ok(true);
                }
                if current.revision >= record.revision || current.id == record.id {
                    return Err("directory entry changed, sync first".into());
                }
                Ok(false)
            }
        }
    }

    /// Called at the leader's serialized admission point. The special
    /// storage and deletion invariants commit with the value in one entry.
    pub fn validate_next(&self, request: &Decision) -> Result<()> {
        let Decision::Publish {
            record,
            destination,
        } = request
        else {
            return Ok(());
        };
        record.validate()?;
        if (record.address.kind == RecordKind::NetworkStorage) != destination.is_some()
            || (destination.is_some() && record.value.is_none())
        {
            return Err("invalid network storage record".into());
        }
        let mut next = Vec::with_capacity(self.records.len() + 1);
        let mut revision = 0;
        for current in &self.records {
            if current.id == record.id {
                return Err("duplicate publication id".into());
            }
            if current.address == record.address {
                revision = current.revision;
            } else {
                next.push(current);
            }
        }
        if record.revision != revision + 1 {
            return Err("directory revision gap".into());
        }
        next.push(record);
        // Leave space for the network ID and SharedSnapshot framing.
        if next.len() > MAX_SHARED_RECORDS
            || serde_json::to_vec(&next)?.len() + 128 > MAX_SHARED_BYTES
        {
            return Err("shared directory capacity reached".into());
        }
        Ok(())
    }

    pub fn apply(&mut self, decision: Decision, claims: &mut crate::database::Claims, index: u64) {
        match decision {
            Decision::Retire(id) => self.retiring = Some(id),
            Decision::Publish {
                record,
                destination,
            } => {
                if destination.is_some() {
                    self.destination = destination;
                }
                if record.address.kind == RecordKind::Database
                    && record.address.scope.as_str() == DATABASE_SCOPE
                    && record.plaintext.is_none()
                {
                    let name = &record.address.name;
                    if claims
                        .get(name)
                        .is_some_and(|c| c.reservation.vacant_revision < record.revision)
                    {
                        claims.remove(name);
                    }
                    self.deleted.insert(name.clone(), record.revision);
                }
                self.records.retain(|r| r.address != record.address);
                self.records.push(*record);
                self.index = index;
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
pub(crate) struct Writer {
    pending: Arc<Mutex<Option<Pending>>>,
    committed: Arc<parking_lot::RwLock<(u64, Arc<Vec<SharedRecord>>)>>,
}

impl Writer {
    pub async fn confirm(&self, decision: Decision) -> Result<()> {
        let (reply, ack) = oneshot::channel();
        {
            let mut pending = self.pending.lock();
            if pending.as_ref().is_some_and(|p| !p.reply.is_closed()) {
                return Err("another directory change is pending".into());
            }
            *pending = Some(Pending { decision, reply });
        }
        ack.await?
    }

    pub fn pending(&self) -> Option<Decision> {
        self.pending
            .lock()
            .as_ref()
            .filter(|p| !p.reply.is_closed())
            .map(|p| p.decision.clone())
    }

    pub fn since(&self, index: u64) -> Option<(u64, Arc<Vec<SharedRecord>>)> {
        let view = self.committed.read();
        (view.0 > index).then(|| view.clone())
    }

    pub fn resolve(&self, state: &Decisions) {
        if self.committed.read().0 != state.index {
            *self.committed.write() = (state.index, Arc::new(state.records.clone()));
        }
        let mut pending = self.pending.lock();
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

#[cfg(test)]
pub(crate) fn storage(byte: u8) -> Decision {
    use tako_network::{
        LocalDeviceKeys, RequestId,
        sealed::{Ciphertext, SealedValue},
        shared::*,
    };
    let keys = LocalDeviceKeys::generate().unwrap();
    let issuer: tako_network::DeviceId = "ab".repeat(32).parse().unwrap();
    let record = SharedRecord {
        id: RequestId::random().unwrap(),
        address: RecordAddress {
            scope: STORAGE_SCOPE.parse().unwrap(),
            kind: RecordKind::NetworkStorage,
            name: NETWORK_STORE.into(),
        },
        revision: 1,
        issuer: issuer.clone(),
        author: issuer.clone(),
        plaintext: None,
        value: Some(Ciphertext::encrypt(&[1; 32], b"sealed test value", b"test").unwrap()),
        keys: BTreeMap::from([(
            issuer,
            SealedValue::seal(&keys.encryption_public_key().unwrap(), &[1; 32], b"test").unwrap(),
        )]),
    };
    Decision::Publish {
        record: Box::new(record),
        destination: Some([byte; 32]),
    }
}

#[cfg(test)]
pub(crate) fn database(name: &str, revision: u64) -> Decision {
    use tako_network::shared::*;
    let issuer: tako_network::DeviceId = "ab".repeat(32).parse().unwrap();
    let record = SharedRecord {
        id: tako_network::RequestId::random().unwrap(),
        address: RecordAddress {
            scope: DATABASE_SCOPE.parse().unwrap(),
            kind: RecordKind::Database,
            name: name.into(),
        },
        revision,
        issuer: issuer.clone(),
        author: issuer,
        plaintext: (revision == 1).then(|| PlainContent {
            value: "test".into(),
            expires_on: None,
        }),
        keys: BTreeMap::new(),
        value: None,
    };
    Decision::Publish {
        record: Box::new(record),
        destination: None,
    }
}

#[cfg(all(test, target_os = "linux"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn competing_writers_on_different_voters_get_the_same_result() {
    use crate::{Brokers, PeerMap};
    use std::time::Duration;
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
    // A large recipient set crosses both the ordinary frame limit and
    // Raft's normal batch size. Both writers target the same revision of
    // the same storage destination, so only the revision fence can decide.
    let large_binding = || {
        let mut proposal = storage(1);
        let Decision::Publish { record, .. } = &mut proposal else {
            unreachable!()
        };
        let wrap = record.keys[&record.issuer].clone();
        for i in 0..750 {
            record
                .keys
                .insert(format!("{i:064x}").parse().unwrap(), wrap.clone());
        }
        assert!(serde_json::to_vec(&proposal).unwrap().len() > 1024 * 1024);
        proposal
    };
    for (first, second) in [
        (Decision::Retire(2), Decision::Retire(3)),
        (large_binding(), large_binding()),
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
        if let Decision::Publish { record, .. } = &accepted {
            // Lose the publisher immediately after Raft confirmation, before
            // its network worker can publish anything to the peer directory.
            nodes[if a.is_ok() { 1 } else { 2 }].stop();
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if let Some((index, records)) = nodes[0].records_since(0) {
                        assert_eq!(records.as_slice(), std::slice::from_ref(record.as_ref()));
                        assert!(nodes[0].records_since(index).is_none());
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            })
            .await
            .unwrap();
            nodes[0].confirm(accepted).await.unwrap();
            assert!(nodes[0].confirm(refused).await.is_err());
            break;
        }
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
    state.apply(database("db0", 2), &mut claims, 1);
    assert_eq!(state.deleted["db0"], 2);
    assert!(request(4096).decide(&claims, 1).unwrap().is_some());
}
