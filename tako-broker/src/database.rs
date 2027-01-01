//! One Raft decision per vacant directory revision. Claims are independent
//! of JetStream: a SQL-only network never needs to provision a broker.
use crate::Result;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, sync::Arc, time::Duration};
use tako_core::DatabaseEngine;
use tokio::sync::oneshot;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct Reservation {
    pub name: String,
    pub vacant_revision: u64,
    pub generation: String,
    pub engine: DatabaseEngine,
    pub nonce: [u8; 16],
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Claim {
    pub server: u64,
    pub reservation: Reservation,
}

pub(crate) type Claims = BTreeMap<String, Claim>;

impl Reservation {
    pub fn decide(mut self, claims: &Claims, server: u64) -> Result<Option<Claim>> {
        tako_core::validate_database_name(&self.name)?;
        tako_core::validate_database_generation(&self.generation)?;
        // Bound the number of active database claims in a compacted snapshot.
        if claims.len() >= 4096 && !claims.contains_key(&self.name) {
            return Err("database directory capacity reached".into());
        }
        if let Some(existing) = claims.get(&self.name) {
            let prior = &existing.reservation;
            if self.vacant_revision < prior.vacant_revision {
                return Ok(None);
            }
            if self.vacant_revision == prior.vacant_revision {
                if server != existing.server
                    || self.engine != prior.engine
                    || self.nonce == prior.nonce
                {
                    return Ok(None);
                }
                self.generation.clone_from(&prior.generation);
            }
        }
        Ok(Some(Claim {
            server,
            reservation: self,
        }))
    }
}

struct Request {
    reservation: Reservation,
    reply: oneshot::Sender<Result<String>>,
}

#[derive(Clone, Default)]
pub(crate) struct Directory {
    requests: Arc<Mutex<Vec<Request>>>,
    local: Arc<Mutex<BTreeMap<String, (String, DatabaseEngine)>>>,
}

impl Directory {
    pub fn take_reservation(&self, name: &str, generation: &str, engine: DatabaseEngine) -> bool {
        let mut local = self.local.lock();
        if local
            .get(name)
            .is_some_and(|(g, e)| g == generation && *e == engine)
        {
            local.remove(name);
            return true;
        }
        false
    }

    pub async fn reserve(&self, reservation: Reservation) -> Result<String> {
        let (tx, rx) = oneshot::channel();
        {
            let mut pending = self.requests.lock();
            pending.retain(|p| !p.reply.is_closed());
            if pending.len() >= 128 {
                return Err("too many concurrent database creations".into());
            }
            pending.push(Request {
                reservation,
                reply: tx,
            });
        }
        tokio::time::timeout(Duration::from_secs(15), rx)
            .await
            .map_err(|_| "could not confirm the database reservation with a quorum")??
    }

    pub fn pending(&self) -> Option<Reservation> {
        self.requests
            .lock()
            .iter()
            .find(|p| !p.reply.is_closed())
            .map(|p| p.reservation.clone())
    }

    // Executed only after persisting committed Raft entries. A retry on the
    // same host resumes the original generation and its original backup key.
    pub fn resolve(
        &self,
        claims: &Claims,
        deleted: &BTreeMap<String, u64>,
        server: u64,
        raft_index: u64,
    ) {
        self.local.lock().retain(|name, (generation, _)| {
            claims.get(name).is_some_and(|claim| {
                claim.server == server && claim.reservation.generation == *generation
            })
        });
        let mut pending = self.requests.lock();
        pending.retain(|request| !request.reply.is_closed());
        let mut i = 0;
        while i < pending.len() {
            let proposed = &pending[i].reservation;
            if deleted
                .get(&proposed.name)
                .is_some_and(|&r| r > proposed.vacant_revision)
            {
                let _ = pending
                    .swap_remove(i)
                    .reply
                    .send(Err("database deleted, sync the network and retry".into()));
                continue;
            }
            let Some(claim) = claims.get(&proposed.name) else {
                i += 1;
                continue;
            };
            let winner = &claim.reservation;
            if winner.vacant_revision < proposed.vacant_revision {
                i += 1;
                continue;
            }
            let result = if winner.vacant_revision == proposed.vacant_revision
                && claim.server == server
                && winner.engine == proposed.engine
            {
                if winner.nonce != proposed.nonce {
                    i += 1;
                    continue;
                }
                self.local.lock().insert(
                    winner.name.clone(),
                    (winner.generation.clone(), winner.engine),
                );
                tracing::info!(target: "tako::audit", audit = "database", server,
                    raft_index, database = %winner.name, engine = ?winner.engine,
                    "Confirmed a local database reservation");
                Ok(winner.generation.clone())
            } else {
                Err(format!("Database {} was reserved by another create. Refresh the network and retry on its home server.", proposed.name).into())
            };
            let _ = pending.swap_remove(i).reply.send(result);
        }
    }
}
