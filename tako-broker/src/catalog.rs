//! Server-owned deployment reports. Only the authenticated owner can replace
//! its observations. A committed report never instructs a peer to run code.
use crate::Result;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};
use tako_core::{RELEASE_HISTORY_LIMIT, SharedRelease};

pub type Inventory = BTreeMap<String, Vec<SharedRelease>>;

/// One committed source of a local image. The same version can be running
/// on several servers, each with its own set of image digests.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActiveImage {
    pub app: String,
    pub version: String,
    pub digest: String,
    pub manifest_sha256: String,
    pub server: u64,
}

// Leave space in the control transport for placements, membership and framing.
// A deployment updates independently of the size of a server's other projects.
pub(crate) const MAX_CATALOG: usize = 4 * 1024 * 1024;
const MAX_UPDATE: usize = 256 * 1024;

// A version label alone cannot identify an artifact. Two architectures can
// share a version, yet have different manifests or registry digests. Match
// immutable metadata exactly and keep deployment-specific fields on the copy.
#[derive(Clone, Serialize, Deserialize)]
struct Build {
    metadata: SharedRelease,
    copies: BTreeMap<u64, CopyState>,
}

#[derive(Clone, Serialize, Deserialize)]
struct CopyState {
    position: u8,
    current: bool,
    deployed_at_unix_secs: Option<i64>,
    secrets_digest: Option<String>,
}

impl Build {
    fn on(&self, server: u64) -> Option<(u8, SharedRelease)> {
        let copy = self.copies.get(&server)?;
        let mut release = self.metadata.clone();
        release.release.current = copy.current;
        release.release.deployed_at_unix_secs = copy.deployed_at_unix_secs;
        release.secrets_digest.clone_from(&copy.secrets_digest);
        Some((copy.position, release))
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub(crate) struct Catalog {
    // Keep a revision even after the owner's final withdrawal. An old
    // in-flight report cannot resurrect a deletion.
    revisions: BTreeMap<u64, u64>,
    apps: BTreeMap<String, Vec<Build>>,
}

impl Catalog {
    fn releases(&self, server: u64, app: &str) -> Vec<SharedRelease> {
        let mut copies = self
            .apps
            .get(app)
            .into_iter()
            .flatten()
            .filter_map(|build| build.on(server))
            .collect::<Vec<_>>();
        copies.sort_unstable_by_key(|(position, _)| *position);
        copies.into_iter().map(|(_, release)| release).collect()
    }

    fn inventory(&self, server: u64) -> Inventory {
        self.apps
            .keys()
            .filter_map(|app| {
                let releases = self.releases(server, app);
                (!releases.is_empty()).then(|| (app.clone(), releases))
            })
            .collect()
    }

    pub(crate) fn remove(&mut self, server: &u64) {
        if self.revisions.remove(server).is_none() {
            return;
        }
        self.apps.retain(|_, builds| {
            builds.retain_mut(|build| {
                build.copies.remove(server);
                !build.copies.is_empty()
            });
            !builds.is_empty()
        });
    }
}

// Keep remote reports normalized in memory too. Only the local owner needs
// a complete inventory for the periodic comparison with installed releases.
#[derive(Default)]
struct View {
    catalog: Catalog,
    peers: crate::PeerMap,
    local: Inventory,
}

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
    releases.iter().filter(|r| !r.release.current).count() <= RELEASE_HISTORY_LIMIT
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
                && r.valid_artifact()
        })
}

impl Update {
    pub(crate) fn apply(self, catalog: &mut Catalog, server: u64, index: u64) {
        if self.base != catalog.revisions.get(&server).copied().unwrap_or_default() {
            return;
        }
        catalog.revisions.insert(server, index);
        let builds = catalog.apps.entry(self.app.clone()).or_default();
        for build in builds.iter_mut() {
            build.copies.remove(&server);
        }
        for (position, mut metadata) in self.releases.into_iter().enumerate() {
            let copy = CopyState {
                position: position as u8,
                current: std::mem::take(&mut metadata.release.current),
                deployed_at_unix_secs: metadata.release.deployed_at_unix_secs.take(),
                secrets_digest: metadata.secrets_digest.take(),
            };
            if let Some(build) = builds.iter_mut().find(|b| b.metadata == metadata) {
                build.copies.insert(server, copy);
            } else {
                builds.push(Build {
                    metadata,
                    copies: [(server, copy)].into(),
                });
            }
        }
        builds.retain(|build| !build.copies.is_empty());
        if builds.is_empty() {
            catalog.apps.remove(&self.app);
        }
    }

    pub(crate) fn check(&self, catalog: &Catalog, server: u64) -> Result<bool> {
        if server == 0
            || !valid(&self.app, &self.releases)
            || serde_json::to_vec(self)?.len() > MAX_UPDATE
        {
            return Err("invalid or oversized deployment report".into());
        }
        if catalog.revisions.get(&server).copied().unwrap_or_default() != self.base
            || catalog.releases(server, &self.app) == self.releases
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
    visible: Arc<RwLock<View>>,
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

    pub(crate) fn pending(&self, server: u64) -> Option<Update> {
        let view = self.visible.read();
        let current = &view.local;
        let local = self.local.read();
        let local = local.as_ref()?;
        let base = view
            .catalog
            .revisions
            .get(&server)
            .copied()
            .unwrap_or_default();
        // Withdraw deletions first so reclaimed space is immediately reusable.
        if let Some(app) = current.keys().find(|a| !local.contains_key(*a)) {
            return Some(Update {
                base,
                app: app.clone(),
                releases: vec![],
            });
        }
        let (app, releases) = local.iter().find(|(a, v)| current.get(*a) != Some(*v))?;
        Some(Update {
            base,
            app: app.clone(),
            releases: releases.clone(),
        })
    }

    pub(crate) fn refresh(&self, committed: &Catalog, peers: &crate::PeerMap, local: u64) {
        let mut visible = self.visible.write();
        if visible.peers != *peers {
            visible.peers.clone_from(peers);
        }
        if visible.catalog.revisions == committed.revisions {
            return;
        }
        if visible.catalog.revisions.get(&local) != committed.revisions.get(&local) {
            visible.local = committed.inventory(local);
            if let Some(&revision) = committed.revisions.get(&local) {
                tracing::info!(target: "tako::audit", audit = "releases", server = local,
                    raft_index = revision, deployments = visible.local.len(),
                    "Refreshed the committed local release inventory");
            }
        }
        visible.catalog.clone_from(committed);
    }

    pub(crate) fn clear(&self) {
        *self.visible.write() = View::default();
    }

    pub(crate) fn active_images(&self, platform: &str) -> Option<Vec<ActiveImage>> {
        let view = self.visible.read();
        if view.peers.is_empty() || self.local.read().is_none() {
            return None;
        }
        let mut images = Vec::new();
        for (app, builds) in &view.catalog.apps {
            for build in builds {
                let meta = &build.metadata;
                if meta.cache_platform.as_deref() != Some(platform) {
                    continue;
                }
                let Some(artifact) = &meta.artifact else {
                    continue;
                };
                for (&server, copy) in &build.copies {
                    if !copy.current || !view.peers.contains_key(&server) {
                        continue;
                    }
                    images.extend(artifact.local_digests().map(|digest| ActiveImage {
                        app: app.clone(),
                        version: meta.release.version.clone(),
                        digest: digest.to_owned(),
                        manifest_sha256: meta.manifest_sha256.clone(),
                        server,
                    }));
                }
            }
        }
        Some(images)
    }

    pub(crate) fn deployment(&self, app: &str) -> Vec<tako_core::ReleaseReplica> {
        let view = self.visible.read();
        view.catalog
            .revisions
            .iter()
            .filter(|(server, _)| view.peers.contains_key(*server))
            .map(|(&server, &revision)| tako_core::ReleaseReplica {
                server: format!("{server:016x}"),
                revision,
                releases: view.catalog.releases(server, app),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::Controller;
    use tako_core::{ReleaseArtifact, ReleaseInfo};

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
            artifact: None,
            cache_platform: None,
            git_commit: None,
            secrets_digest: Some("a".repeat(64)),
        }
    }

    fn local_image(platform: &str, digest: &str) -> SharedRelease {
        SharedRelease {
            cache_platform: Some(platform.into()),
            artifact: Some(ReleaseArtifact::Local {
                digest: digest.into(),
            }),
            ..release("v1")
        }
    }

    #[test]
    fn active_images_filter_per_copy_platform_scope_and_membership() {
        let local = Reports::default();
        let mut catalog = Catalog::default();
        let platform = "linux/amd64";
        let digest = format!("sha256:{}", "d".repeat(64));
        let image = local_image(platform, &digest);
        let mut scoped = image.clone();
        scoped.cache_platform = None;
        let mut retained = image.clone();
        retained.release.current = false;
        let arm = local_image("linux/arm64", &format!("sha256:{}", "e".repeat(64)));
        let mut peers = crate::PeerMap::new();
        for (server, release) in [
            (1, image.clone()),
            (2, retained),
            (3, scoped),
            (4, arm),
            (5, image),
        ] {
            peers.insert(server, "127.0.0.1".parse().unwrap());
            let update = Update {
                base: 0,
                app: APP.into(),
                releases: vec![release],
            };
            assert!(update.check(&catalog, server).unwrap());
            update.apply(&mut catalog, server, server);
        }
        local.refresh(&catalog, &peers, 3);
        assert_eq!(local.active_images(platform), None);
        local.set(Inventory::new()).unwrap();
        let sources = |platform| {
            local
                .active_images(platform)
                .unwrap()
                .into_iter()
                .map(|i| i.server)
                .collect::<Vec<_>>()
        };
        assert_eq!(sources(platform), [1, 5]);
        assert_eq!(sources("linux/arm64"), [4]);
        peers.remove(&1);
        local.refresh(&catalog, &peers, 3);
        assert_eq!(sources(platform), [5]);
        catalog.remove(&5);
        local.refresh(&catalog, &peers, 3);
        assert!(sources(platform).is_empty());
        local.clear();
        assert_eq!(local.active_images(platform), None);
    }

    #[test]
    fn shared_builds_preserve_per_server_state_and_reclaim_the_last_reference() {
        let mut catalog = Catalog::default();
        let mut first = release("v1");
        first.release.description = Some("one shared description".into());
        first.artifact = Some(tako_core::ReleaseArtifact::Registry {
            reference: format!("registry.example.com/shop@sha256:{}", "c".repeat(64)),
        });
        let mut retained = first.clone();
        retained.release.current = false;
        retained.release.deployed_at_unix_secs = Some(90);
        retained.secrets_digest = Some("d".repeat(64));
        let other = release("v2");
        let report = |base, releases| Update {
            base,
            app: APP.into(),
            releases,
        };
        report(0, vec![first.clone()]).apply(&mut catalog, 1, 17);
        report(0, vec![other.clone(), retained.clone()]).apply(&mut catalog, 2, 18);
        let saved = serde_json::to_string(&catalog).unwrap();
        assert_eq!(saved.matches("one shared description").count(), 1);
        let mut catalog: Catalog = serde_json::from_str(&saved).unwrap();
        assert_eq!(catalog.releases(1, APP), [first.clone()]);
        assert_eq!(catalog.releases(2, APP), [other.clone(), retained.clone()]);
        assert!(
            !report(18, vec![other, retained.clone()])
                .check(&catalog, 2)
                .unwrap()
        );

        // A per-platform build may have the same label and a different image.
        let mut variant = first.clone();
        variant.artifact = Some(tako_core::ReleaseArtifact::Local {
            digest: format!("sha256:{}", "f".repeat(64)),
        });
        report(0, vec![variant.clone()]).apply(&mut catalog, 4, 19);
        assert_eq!(catalog.releases(4, APP), [variant]);
        catalog.remove(&4);
        let mut variant = first;
        variant.manifest_sha256 = "e".repeat(64);
        report(0, vec![variant.clone()]).apply(&mut catalog, 3, 20);
        assert_eq!(catalog.apps[APP].len(), 3);
        assert_eq!(catalog.releases(3, APP), [variant]);
        report(17, vec![]).apply(&mut catalog, 1, 21);
        assert_eq!(catalog.releases(2, APP)[1], retained);
        catalog.remove(&2);
        assert_eq!(catalog.apps[APP].len(), 1);
        catalog.remove(&3);
        assert!(catalog.apps.is_empty());
        assert_eq!(catalog.revisions, [(1, 21)].into());
    }

    #[test]
    fn ten_retained_versions_do_not_displace_an_older_active_release() {
        let mut versions = vec![release("running")];
        for i in 0..RELEASE_HISTORY_LIMIT {
            let mut old = release(&format!("v{i}"));
            old.release.current = false;
            versions.push(old);
        }
        assert!(valid(APP, &versions));
        versions[0].release.current = false;
        assert!(!valid(APP, &versions));
    }

    #[test]
    fn only_committed_releases_are_visible_and_deletions_survive_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let open = || Controller::open(&dir.path().join("raft"), "network", 1, true).unwrap();
        let local = Reports::default();
        let mut c = open();
        c.ready().unwrap();
        let platform = "linux/amd64";
        let image = |hex: &str| ReleaseArtifact::Local {
            digest: format!("sha256:{}", hex.repeat(64)),
        };
        let mut compose = release("v1");
        compose.cache_platform = Some(platform.into());
        compose.artifact = Some(ReleaseArtifact::Compose {
            services: [
                ("api".into(), image("1")),
                ("worker".into(), image("1")),
                ("web".into(), image("2")),
                (
                    "db".into(),
                    ReleaseArtifact::Registry {
                        reference: format!("example.com/db@sha256:{}", "3".repeat(64)),
                    },
                ),
            ]
            .into(),
        });
        local.set([(APP.into(), vec![compose])].into()).unwrap();
        assert_eq!(local.active_images(platform), None);
        let first = local.pending(1).unwrap();
        let mut peer_request = raft::eraftpb::Message {
            from: 2,
            to: 1,
            ..Default::default()
        };
        peer_request.set_msg_type(raft::eraftpb::MessageType::MsgPropose);
        assert!(c.receive(peer_request).is_err());
        c.report(2, first.clone()).unwrap();
        c.ready().unwrap();
        assert!(c.releases().revisions.is_empty());
        c.report(1, first.clone()).unwrap();
        assert!(c.releases().revisions.is_empty());
        let peers = [(1, "127.0.0.1".parse().unwrap())].into();
        local.refresh(c.releases(), &peers, 1);
        assert_eq!(local.active_images(platform), Some(vec![]));
        c.ready().unwrap();
        assert_eq!(c.releases().releases(1, APP), first.releases);
        local.refresh(c.releases(), &peers, 1);
        let expected = |hex: &str| ActiveImage {
            app: APP.into(),
            version: "v1".into(),
            digest: format!("sha256:{}", hex.repeat(64)),
            manifest_sha256: "b".repeat(64),
            server: 1,
        };
        assert_eq!(
            local.active_images(platform),
            Some(vec![expected("1"), expected("2")])
        );
        assert!(local.pending(1).is_none());
        assert_eq!(local.deployment(APP)[0].releases, first.releases);
        assert!(local.deployment("shop/staging")[0].releases.is_empty());
        local.refresh(c.releases(), &Default::default(), 1);
        assert!(local.deployment(APP).is_empty());
        assert_eq!(local.active_images(platform), None);

        drop(c);
        let mut c = open();
        c.ready().unwrap();
        // The empty state before scanning the local store is not a deletion.
        assert!(Reports::default().pending(1).is_none());
        local.refresh(c.releases(), &peers, 1);
        local.set(Inventory::new()).unwrap();
        let delete = local.pending(1).unwrap();
        c.report(1, delete).unwrap();
        c.ready().unwrap();
        let revision = c.releases().revisions[&1];
        drop(c);
        let mut c = open();
        c.ready().unwrap();
        c.report(1, first).unwrap();
        c.ready().unwrap();
        assert!(c.releases().apps.is_empty());
        assert_eq!(c.releases().revisions[&1], revision);
        local.refresh(c.releases(), &peers, 1);
        assert_eq!(local.active_images(platform), Some(vec![]));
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
        let mut mutable = release("v1");
        mutable.artifact = Some(tako_core::ReleaseArtifact::Registry {
            reference: "registry.example.com/shop:latest".into(),
        });
        assert!(local.set([(APP.into(), vec![mutable])].into()).is_err());
        let mut huge = release("v1");
        huge.release.description = Some("x".repeat(MAX_UPDATE));
        assert!(local.set([(APP.into(), vec![huge])].into()).is_err());
        for releases in [vec![release("../v2")], vec![release("v1"), release("v2")]] {
            assert!(local.set([(APP.into(), releases)].into()).is_err());
        }
        assert_eq!(local.pending(1).unwrap().releases, [original]);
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
            let base = first
                .releases()
                .revisions
                .get(&1)
                .copied()
                .unwrap_or_default();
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
        assert_eq!(restored.releases().releases(1, APP), [release("v139")]);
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
