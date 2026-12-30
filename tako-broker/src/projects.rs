//! One history per deployment, shared by its replicas. Register before
//! opening a stream and retire only after the local deployment has drained.
use crate::{Bus, Result, service::Members, stream::conflict};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::PathBuf,
    sync::Arc,
};

#[derive(Serialize, Deserialize)]
struct History {
    scope: String,
    owners: BTreeSet<u64>,
}

#[derive(Default)]
struct Local {
    scope: Option<String>,
}

pub(crate) struct Projects {
    node: u64,
    members: Members,
    root: PathBuf,
    // Serialize first use and retirement per deployment, never across apps.
    local: Mutex<BTreeMap<String, Arc<Mutex<Local>>>>,
}

impl Projects {
    pub(crate) fn new(node: u64, members: Members, root: PathBuf) -> Result<Self> {
        fs::create_dir_all(&root)?;
        Ok(Self {
            node,
            members,
            root,
            local: Default::default(),
        })
    }

    pub(crate) fn scope(&self, bus: &Bus, app: &str, retire: bool) -> Result<Option<String>> {
        let key = hex::encode(Sha256::digest(app.as_bytes()));
        let marker = self.root.join(&key);
        let entry = self.local.lock().entry(key.clone()).or_default().clone();
        let mut local = entry.lock();
        if retire {
            local.scope = None;
            // Deleting a stateless app must never provision a broker.
            if !marker.try_exists()? {
                return Ok(None);
            }
        } else if let Some(scope) = &local.scope {
            return Ok(Some(scope.clone()));
        } else if !marker.try_exists()? {
            // Write ahead of the remote CAS. After a crash an offline
            // broker cannot be mistaken for an app without durable data.
            fs::File::create_new(&marker)?.sync_all()?;
            fs::File::open(&self.root)?.sync_all()?;
        }
        let catalog = bus.namespace("@projects");
        catalog.ensure()?;
        for _ in 0..16 {
            let current = catalog.last(&key)?;
            let seq = current.as_ref().map_or(0, |r| r.seq);
            let mut history: History = match current {
                Some(row) => serde_json::from_slice(&row.bytes)?,
                None if retire => {
                    fs::remove_file(&marker)?;
                    return Ok(None);
                }
                None => History {
                    scope: String::new(),
                    owners: BTreeSet::new(),
                },
            };
            let revoked = (self.members)().revoked;
            if revoked.contains(&self.node) {
                return Err("project owner was revoked".into());
            }
            // Empty on disk means explicit retirement. A failed server can
            // be the only registered owner of a fully replicated history.
            // Transfer ownership in one CAS, never via a temporary tombstone.
            let retired = history.owners.is_empty();
            if retire && !retired && !history.owners.contains(&self.node) {
                // A marker may predate a failed first registration.
                fs::remove_file(&marker)?;
                return Ok(None);
            }
            let size = history.owners.len();
            history.owners.retain(|id| !revoked.contains(id));
            let removed = size - history.owners.len();
            if retire {
                history.owners.remove(&self.node);
            } else {
                if retired {
                    // A tombstone is also a durable cleanup intent. A retry
                    // may delete the old streams, never the next generation.
                    if !history.scope.is_empty() {
                        bus.workflows(&history.scope).delete()?;
                        bus.channels(&history.scope).delete()?;
                    }
                    let mut nonce = [0u8; 16];
                    getrandom::fill(&mut nonce).map_err(|e| e.to_string())?;
                    history.scope = format!("{app}@{}", hex::encode(nonce));
                }
                if !history.owners.insert(self.node) && removed == 0 {
                    local.scope = Some(history.scope);
                    return Ok(local.scope.clone());
                }
            }
            match catalog.append(&key, serde_json::to_vec(&history)?, Some(seq), None) {
                Err(e) if conflict(&e) => continue,
                Err(e) => return Err(e),
                Ok(_) => {}
            }
            if !retire {
                local.scope = Some(history.scope);
                return Ok(local.scope.clone());
            }
            if history.owners.is_empty() {
                bus.workflows(&history.scope).delete()?;
                bus.channels(&history.scope).delete()?;
            }
            fs::remove_file(&marker)?;
            fs::File::open(&self.root)?.sync_all()?;
            return Ok(None);
        }
        Err("could not confirm project ownership".into())
    }
}

#[cfg(test)]
#[test]
#[ignore = "requires nats-server"]
fn last_replica_retires_both_histories_and_never_reuses_the_name() {
    let root = tempfile::tempdir().unwrap();
    let mut cluster = crate::testing::Cluster::new(root.path(), 79, 1);
    cluster.start();
    let membership = Arc::new(parking_lot::RwLock::new(
        crate::service::Membership::default(),
    ));
    let connect = |id| {
        let members = membership.clone();
        let bus = cluster.connect(0);
        let projects = Projects::new(
            id,
            Arc::new(move || members.read().clone()),
            root.path().join(id.to_string()),
        )
        .unwrap();
        assert!(bus.projects.set(projects).is_ok());
        bus
    };
    let a = connect(1);
    let b = connect(2);
    let app = "orders/production";
    let first = a.project_scope(app).unwrap();
    assert_eq!(b.project_scope(app).unwrap(), first);
    let streams = [a.workflows(&first), a.channels(&first)];
    for stream in &streams {
        stream.ensure().unwrap();
        stream.append("history", vec![42], None, None).unwrap();
    }
    a.retire_project(app).unwrap();
    for stream in &streams {
        assert_eq!(stream.last("history").unwrap().unwrap().bytes, [42]);
    }
    membership.write().revoked.insert(2);
    let replacement = connect(3);
    assert_eq!(replacement.project_scope(app).unwrap(), first);
    for stream in &streams {
        assert_eq!(stream.last("history").unwrap().unwrap().bytes, [42]);
    }
    assert!(connect(2).retire_project(app).is_err());
    let restarted = connect(3);
    restarted.pause();
    assert!(restarted.retire_project(app).is_err());
    restarted.retire_project("stateless/production").unwrap();
    let restarted = connect(3);
    restarted.retire_project(app).unwrap();
    restarted.retire_project(app).unwrap();
    for stream in &streams {
        assert!(a.inspect(stream.name()).is_err());
    }
    let fresh = a.project_scope(app).unwrap();
    assert_ne!(first, fresh);
    assert_eq!(restarted.project_scope(app).unwrap(), fresh);
}
