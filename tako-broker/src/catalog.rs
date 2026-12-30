//! Server-owned deployment reports. Only the authenticated owner can replace
//! its observations. A committed report never instructs a peer to run code.
use crate::Result;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};
use tako_core::SharedRelease;

pub type Inventory = BTreeMap<String, Vec<SharedRelease>>;

// Leave space in the control transport for placements, membership and framing.
// A deployment updates independently of the size of a server's other projects.
pub(crate) const MAX_CATALOG: usize = 4 * 1024 * 1024;
const MAX_UPDATE: usize = 128 * 1024;

#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Owner {
    // The last applied Raft index, retained even after this owner deletes
    // its last release. An old in-flight report cannot resurrect a deletion.
    pub revision: u64,
    pub apps: Inventory,
}

pub(crate) type Catalog = BTreeMap<u64, Owner>;

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Update {
    pub base: u64,
    pub app: String,
    pub releases: Vec<SharedRelease>,
}

fn digest(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn valid(app: &str, releases: &[SharedRelease]) -> bool {
    let Some((project, env)) = tako_core::split_project_deployment_id(app) else {
        return false;
    };
    let label = |s: &str| {
        !s.is_empty()
            && s.len() <= 63
            && s.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-_".contains(&b))
    };
    if !label(project) || !label(env) {
        return false;
    }
    let mut versions = BTreeSet::new();
    releases.len() <= 10
        && releases.iter().filter(|r| r.release.current).count() <= 1
        && releases.iter().all(|r| {
            let v = r.release.version.as_str();
            !matches!(v, "" | "." | "..")
                && v.len() <= 128
                && versions.insert(v)
                && v.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
                && r.secrets_digest.as_deref().is_none_or(digest)
                && digest(&r.manifest_sha256)
        })
}

impl Update {
    pub(crate) fn apply(self, catalog: &mut Catalog, server: u64, index: u64) {
        let owner = catalog.entry(server).or_default();
        if self.base != owner.revision {
            return;
        }
        owner.revision = index;
        if self.releases.is_empty() {
            owner.apps.remove(&self.app);
        } else {
            owner.apps.insert(self.app, self.releases);
        }
    }

    pub(crate) fn check(&self, catalog: &Catalog, server: u64) -> Result<bool> {
        if server == 0
            || !valid(&self.app, &self.releases)
            || serde_json::to_vec(self)?.len() > MAX_UPDATE
        {
            return Err("invalid or oversized deployment report".into());
        }
        let current = catalog.get(&server);
        if current.map_or(0, |x| x.revision) != self.base
            || current
                .and_then(|x| x.apps.get(&self.app))
                .map_or(&[][..], Vec::as_slice)
                == self.releases
        {
            return Ok(false);
        }
        let mut after = catalog.clone();
        self.clone().apply(&mut after, server, u64::MAX);
        if serde_json::to_vec(&after)?.len() > MAX_CATALOG {
            return Err("release catalog capacity exceeded".into());
        }
        Ok(true)
    }
}

#[derive(Clone, Default)]
pub(crate) struct Reports {
    // None means we have not loaded a complete inventory yet. Read errors
    // must never be presented as the removal of every application.
    local: Arc<RwLock<Option<Inventory>>>,
    // Expose only durable, applied entries belonging to current server peers.
    visible: Arc<RwLock<Catalog>>,
}

impl Reports {
    pub(crate) fn set(&self, inventory: Inventory) -> Result<()> {
        for (app, releases) in &inventory {
            if releases.is_empty()
                || !valid(app, releases)
                || serde_json::to_vec(releases)?.len() > MAX_UPDATE - 1024
            {
                return Err("invalid or oversized local release inventory".into());
            }
        }
        *self.local.write() = Some(inventory);
        Ok(())
    }

    pub(crate) fn pending(&self, current: Option<&Owner>) -> Option<Update> {
        let local = self.local.read();
        let local = local.as_ref()?;
        let base = current.map_or(0, |v| v.revision);
        // Withdraw deletions first so reclaimed space is immediately reusable.
        if let Some(app) = current.and_then(|o| o.apps.keys().find(|a| !local.contains_key(*a))) {
            return Some(Update {
                base,
                app: app.clone(),
                releases: vec![],
            });
        }
        let (app, releases) = local
            .iter()
            .find(|(a, v)| current.and_then(|o| o.apps.get(*a)) != Some(*v))?;
        Some(Update {
            base,
            app: app.clone(),
            releases: releases.clone(),
        })
    }

    pub(crate) fn refresh(&self, committed: &Catalog, peers: &crate::PeerMap, local: u64) {
        let mut visible = self.visible.write();
        visible.retain(|id, _| peers.contains_key(id) && committed.contains_key(id));
        for (&id, owner) in committed {
            if peers.contains_key(&id)
                && visible.get(&id).map(|v| v.revision) != Some(owner.revision)
            {
                if id == local {
                    tracing::info!(target: "tako::audit", audit = "releases", server = id,
                        raft_index = owner.revision, deployments = owner.apps.len(),
                        "Refreshed the committed local release inventory");
                }
                visible.insert(id, owner.clone());
            }
        }
    }

    pub(crate) fn clear(&self) {
        self.visible.write().clear();
    }

    pub(crate) fn deployment(&self, app: &str) -> Vec<tako_core::ReleaseReplica> {
        self.visible
            .read()
            .iter()
            .map(|(server, owner)| tako_core::ReleaseReplica {
                server: format!("{server:016x}"),
                revision: owner.revision,
                releases: owner.apps.get(app).cloned().unwrap_or_default(),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::Controller;
    use tako_core::ReleaseInfo;

    const APP: &str = "shop/production";

    fn release(version: &str) -> SharedRelease {
        SharedRelease {
            release: ReleaseInfo {
                version: version.into(),
                current: true,
                deployed_at_unix_secs: Some(41),
                commit_message: None,
                description: None,
                git_dirty: None,
                sdk: None,
            },
            manifest_sha256: "b".repeat(64),
            secrets_digest: Some("a".repeat(64)),
        }
    }

    #[test]
    fn only_committed_releases_are_visible_and_deletions_survive_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let open = || Controller::open(&dir.path().join("raft"), "network", 1, true).unwrap();
        let local = Reports::default();
        let mut c = open();
        c.ready().unwrap();
        local
            .set([(APP.into(), vec![release("v1")])].into())
            .unwrap();
        let first = local.pending(None).unwrap();
        let mut peer_request = raft::eraftpb::Message {
            from: 2,
            to: 1,
            ..Default::default()
        };
        peer_request.set_msg_type(raft::eraftpb::MessageType::MsgPropose);
        assert!(c.receive(peer_request).is_err());
        c.report(2, first.clone()).unwrap();
        c.ready().unwrap();
        assert!(c.releases().is_empty());
        c.report(1, first.clone()).unwrap();
        assert!(c.releases().is_empty());
        c.ready().unwrap();
        assert_eq!(c.releases()[&1].apps[APP], first.releases);
        assert!(local.pending(c.releases().get(&1)).is_none());
        let peers = [(1, "127.0.0.1".parse().unwrap())].into();
        local.refresh(c.releases(), &peers, 1);
        assert_eq!(local.deployment(APP)[0].releases, first.releases);
        assert!(local.deployment("shop/staging")[0].releases.is_empty());
        local.refresh(c.releases(), &Default::default(), 1);
        assert!(local.deployment(APP).is_empty());

        drop(c);
        let mut c = open();
        c.ready().unwrap();
        // The empty state before scanning the local store is not a deletion.
        assert!(Reports::default().pending(c.releases().get(&1)).is_none());
        local.set(Inventory::new()).unwrap();
        let delete = local.pending(c.releases().get(&1)).unwrap();
        c.report(1, delete).unwrap();
        c.ready().unwrap();
        let revision = c.releases()[&1].revision;
        drop(c);
        let mut c = open();
        c.ready().unwrap();
        c.report(1, first).unwrap();
        c.ready().unwrap();
        assert!(c.releases()[&1].apps.is_empty());
        assert_eq!(c.releases()[&1].revision, revision);
    }

    #[test]
    fn invalid_or_overlarge_inputs_do_not_erase_valid_inventory() {
        let local = Reports::default();
        let original = release("v1");
        local
            .set([(APP.into(), vec![original.clone()])].into())
            .unwrap();
        let mut bad = release("v1");
        bad.secrets_digest = Some("raw-value".into());
        assert!(local.set([(APP.into(), vec![bad])].into()).is_err());
        let mut huge = release("v1");
        huge.release.description = Some("x".repeat(MAX_UPDATE));
        assert!(local.set([(APP.into(), vec![huge])].into()).is_err());
        for releases in [vec![release("../v2")], vec![release("v1"), release("v2")]] {
            assert!(local.set([(APP.into(), releases)].into()).is_err());
        }
        assert_eq!(local.pending(None).unwrap().releases, [original]);
    }

    #[test]
    fn joining_server_loads_compacted_history_and_placement_together() {
        let dir = tempfile::tempdir().unwrap();
        let open = |id: u64| {
            Controller::open(&dir.path().join(id.to_string()), "network", id, id == 1).unwrap()
        };
        let mut first = open(1u64);
        first.ready().unwrap();
        first.create(crate::control::PRIMARY).unwrap();
        first.ready().unwrap();
        for i in 0..140 {
            let base = first.releases().get(&1).map_or(0, |o| o.revision);
            first
                .report(
                    1,
                    Update {
                        base,
                        app: APP.into(),
                        releases: vec![release(&format!("v{i}"))],
                    },
                )
                .unwrap();
            first.ready().unwrap();
        }
        let mut second = open(2);
        for _ in 0..40 {
            first.tick();
            first.reconcile(&[1, 2], &Default::default()).unwrap();
            for m in first.ready().unwrap() {
                if m.to == 2 {
                    let snap = m.has_snapshot();
                    second.receive(m).unwrap();
                    if snap {
                        first.report_snapshot(2, true);
                    }
                }
            }
            for m in second.ready().unwrap() {
                if m.to == 1 {
                    first.receive(m).unwrap();
                }
            }
        }
        drop(second);
        let restored = open(2);
        assert_eq!(restored.releases()[&1].apps[APP], [release("v139")]);
        assert_eq!(restored.placement(crate::control::PRIMARY).hosts, [1]);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn servers_replicate_rollouts_and_withdrawals_without_running_jetstream() {
        use crate::{Brokers, PeerMap};
        use std::time::Duration;
        let root = tempfile::tempdir().unwrap();
        let peers: PeerMap = (1..=3)
            .map(|i| (i, format!("127.73.21.{i}").parse().unwrap()))
            .collect();
        let peers = Arc::new(peers);
        let nodes = [Brokers::default(), Brokers::default(), Brokers::default()];
        for (i, node) in nodes.iter().enumerate() {
            let members = peers.clone();
            let id = i as u64 + 1;
            node.start(
                root.path().join(id.to_string()),
                "test".into(),
                id,
                members[&id],
                id == 1,
                Arc::new(move || (*members).clone().into()),
            )
            .unwrap();
        }
        let wait = |server: usize, owner: u64, version: Option<&'static str>| {
            let node = nodes[server].clone();
            async move {
                tokio::time::timeout(Duration::from_secs(25), async {
                    loop {
                        if node.release_replicas(APP).iter().any(|r| {
                            r.server == format!("{owner:016x}")
                                && r.releases.first().map(|s| s.release.version.as_str()) == version
                        }) {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                })
                .await
                .expect("timed out waiting for committed release");
            }
        };
        for (i, version) in ["v1", "v2", "v1"].into_iter().enumerate() {
            nodes[i]
                .publish_releases([(APP.into(), vec![release(version)])].into())
                .unwrap();
        }
        for (i, node) in nodes.iter().enumerate() {
            wait(i, 1, Some("v1")).await;
            wait(i, 2, Some("v2")).await;
            wait(i, 3, Some("v1")).await;
            assert!(node.dns_placements().is_empty());
        }
        nodes[1]
            .publish_releases([(APP.into(), vec![release("v1")])].into())
            .unwrap();
        wait(0, 2, Some("v1")).await;
        nodes[1].publish_releases(Inventory::new()).unwrap();
        wait(2, 2, None).await;
        wait(2, 1, Some("v1")).await;
        for node in nodes {
            node.stop();
        }
    }
}
