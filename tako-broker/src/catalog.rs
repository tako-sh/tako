//! Last-reported deployment history, exchanged directly between admitted peers.
//! An observation never instructs a peer to run code.
use crate::{PeerMap, Result};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};
use tako_core::{RELEASE_HISTORY_LIMIT, ReleaseReplica, SharedRelease};

pub type Inventory = BTreeMap<String, Vec<SharedRelease>>;

// Bound each owner independently. Reserve room for the frame and envelope.
pub(crate) const MAX_REPORT: usize = 4 * 1024 * 1024;

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Snapshot {
    pub revision: u64,
    complete: bool,
    apps: Inventory,
}

impl Snapshot {
    pub(crate) fn valid(&self) -> bool {
        self.revision != 0
            && self
                .apps
                .iter()
                .all(|(app, releases)| !releases.is_empty() && valid(app, releases))
    }

    fn replica(&self, app: &str, owner: u64) -> Option<ReleaseReplica> {
        let releases = match self.apps.get(app) {
            Some(releases) => releases.clone(),
            None if self.complete => Vec::new(),
            None => return None,
        };
        Some(ReleaseReplica {
            server: format!("{owner:016x}"),
            revision: self.revision,
            releases,
        })
    }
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

#[derive(Default)]
struct View {
    peers: PeerMap,
    owner: u64,
    pending: Option<(bool, Inventory)>,
    local: Option<Arc<Snapshot>>,
    remote: BTreeMap<u64, Snapshot>,
}

#[derive(Clone, Default)]
pub(crate) struct Reports(Arc<RwLock<View>>);

impl Reports {
    pub(crate) fn set(&self, inventory: Inventory) -> Result<()> {
        let mut size = 128;
        let mut complete = true;
        let mut bounded = Inventory::new();
        for (app, releases) in inventory {
            if releases.is_empty() || !valid(&app, &releases) {
                return Err("invalid local release inventory".into());
            }
            let bytes = app.len() + serde_json::to_vec(&releases)?.len() + 4;
            if bytes > MAX_REPORT - size {
                complete = false;
                continue;
            }
            size += bytes;
            bounded.insert(app, releases);
        }
        let mut view = self.0.write();
        let previous = view
            .pending
            .as_ref()
            .map(|(complete, apps)| (*complete, apps))
            .or_else(|| {
                view.local
                    .as_ref()
                    .map(|report| (report.complete, &report.apps))
            });
        if previous != Some((complete, &bounded)) {
            view.pending = Some((complete, bounded));
        }
        Ok(())
    }

    pub(crate) fn local(&self, epoch: u32) -> Result<Option<Arc<Snapshot>>> {
        let mut view = self.0.write();
        if let Some((complete, apps)) = view.pending.take() {
            let base = u64::from(epoch) << 32;
            let revision = view
                .local
                .as_ref()
                .map_or(base, |report| report.revision)
                .checked_add(1)
                .filter(|revision| revision >> 32 == u64::from(epoch))
                .ok_or("release report revisions exhausted")?;
            view.local = Some(Arc::new(Snapshot {
                revision,
                complete,
                apps,
            }));
        }
        Ok(view.local.clone())
    }

    pub(crate) fn membership(&self, owner: u64, peers: &PeerMap, revoked: &BTreeSet<u64>) {
        let mut view = self.0.write();
        view.owner = owner;
        if view.peers != *peers {
            view.peers.clone_from(peers);
        }
        for id in revoked {
            view.remote.remove(id);
        }
    }

    pub(crate) fn observe(&self, owner: u64, report: Snapshot) {
        let mut view = self.0.write();
        if view.peers.contains_key(&owner)
            && view
                .remote
                .get(&owner)
                .is_none_or(|old| old.revision < report.revision)
        {
            view.remote.insert(owner, report);
        }
    }

    pub(crate) fn clear(&self) {
        *self.0.write() = View::default();
    }

    pub(crate) fn deployment(&self, app: &str) -> Vec<ReleaseReplica> {
        let view = self.0.read();
        view.peers
            .keys()
            .filter_map(|&owner| {
                let snapshot = if view.owner == owner {
                    view.local.as_deref()
                } else {
                    view.remote.get(&owner)
                }?;
                snapshot.replica(app, owner)
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
            artifact: None,
            git_commit: None,
            secrets_digest: Some("a".repeat(64)),
        }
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
    fn newer_withdrawals_survive_delayed_reports_and_membership_outages() {
        let reports = Reports::default();
        let old = Snapshot {
            revision: 1,
            complete: true,
            apps: [(APP.into(), vec![release("v1")])].into(),
        };
        reports.observe(1, old.clone());
        let peers = [(1, "127.0.0.1".parse().unwrap())].into();
        reports.membership(2, &peers, &Default::default());
        assert!(reports.deployment(APP).is_empty());
        reports.observe(1, old.clone());
        reports.observe(
            1,
            Snapshot {
                revision: 2,
                complete: true,
                apps: Inventory::new(),
            },
        );
        reports.observe(1, old);
        assert!(reports.deployment(APP)[0].releases.is_empty());
        reports.membership(2, &Default::default(), &Default::default());
        assert!(reports.deployment(APP).is_empty());
        reports.membership(2, &peers, &Default::default());
        assert_eq!(reports.deployment(APP)[0].revision, 2);
        reports.membership(2, &Default::default(), &[1].into());
        reports.membership(2, &peers, &Default::default());
        assert!(reports.deployment(APP).is_empty());
    }

    #[test]
    fn oversized_project_does_not_block_other_updates_or_claim_the_project_was_deleted() {
        let reports = Reports::default();
        let mut huge = release("v1");
        huge.release.description = Some("x".repeat(MAX_REPORT));
        reports
            .set(
                [
                    ("archive/production".into(), vec![huge]),
                    (APP.into(), vec![release("v2")]),
                ]
                .into(),
            )
            .unwrap();
        let snapshot = reports.local(1).unwrap().unwrap();
        assert!(snapshot.replica("archive/production", 1).is_none());
        assert_eq!(snapshot.replica(APP, 1).unwrap().releases, [release("v2")]);
        let mut bad = release("v3");
        bad.secrets_digest = Some("raw-value".into());
        assert!(reports.set([(APP.into(), vec![bad])].into()).is_err());
        assert_eq!(
            reports.local(1).unwrap().unwrap().revision,
            snapshot.revision
        );
    }

    #[test]
    fn a_reopened_owner_supersedes_any_previous_snapshot() {
        let root = tempfile::tempdir().unwrap();
        let open = || {
            crate::control::Controller::open(&root.path().join("control"), "network", 1, true)
                .unwrap()
        };
        let previous = open();
        let epoch = previous.report_epoch();
        let owner = Reports::default();
        owner
            .set([(APP.into(), vec![release("v1")])].into())
            .unwrap();
        owner.local(epoch).unwrap();
        owner
            .set([(APP.into(), vec![release("v2")])].into())
            .unwrap();
        let old = owner.local(epoch).unwrap().unwrap();
        drop(previous);

        let restarted = open();
        let owner = Reports::default();
        owner.set(Inventory::new()).unwrap();
        let new = owner.local(restarted.report_epoch()).unwrap().unwrap();
        assert!(new.revision > old.revision);

        let observer = Reports::default();
        observer.membership(
            2,
            &[(1, "127.0.0.1".parse().unwrap())].into(),
            &Default::default(),
        );
        observer.observe(1, (*new).clone());
        observer.observe(1, (*old).clone());
        assert!(observer.deployment(APP)[0].releases.is_empty());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn servers_share_release_reports_and_withdrawals_without_a_control_quorum() {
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
                false,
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
                .expect("timed out waiting for release report");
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
