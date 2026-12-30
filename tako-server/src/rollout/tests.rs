use super::*;
use std::{
    os::unix::fs::symlink,
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
};
use tako_broker::{Brokers, PeerMap, rollout::Release};

fn uid() -> u32 {
    rustix::process::geteuid().as_raw()
}

#[tokio::test]
async fn only_fenced_copies_can_skip_writer_probes() {
    use crate::state_store::{DatabaseSecrets, StoredDatabase};
    use crate::tls::{CertManager, CertManagerConfig};

    let dir = tempfile::tempdir().unwrap();
    let certificates = Arc::new(CertManager::new(CertManagerConfig {
        cert_dir: dir.path().join("certs"),
        ..Default::default()
    }));
    let state =
        ServerState::new(dir.path().into(), certificates, None, Default::default()).unwrap();
    for name in ["first", "second"] {
        state
            .state_store
            .create_database(&StoredDatabase {
                name: name.into(),
                engine: tako_core::DatabaseEngine::Sql,
                generation: "0123456789abcdef0123456789abcdef".into(),
                created_at_unix_secs: 7,
                secrets: DatabaseSecrets {
                    backup_key_base64: "a2V5".into(),
                    backup: None,
                },
            })
            .unwrap();
        let root = state.databases.database_dir(name);
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("prepared-move"), "incomplete").unwrap();
        assert!(database_probes(&state).await.is_none());
        fs::write(root.join("fenced"), "destination").unwrap();
        assert!(database_probes(&state).await.is_some());
    }
}

struct Host {
    root: PathBuf,
    node: Brokers,
    agent: tokio::task::JoinHandle<()>,
    ready: Arc<AtomicBool>,
    management: Arc<crate::management_rpc::ManagementGate>,
}

impl Host {
    fn launch(dir: &Path, id: u64) -> Self {
        let root = dir.join(id.to_string());
        let node = Brokers::default();
        let members: PeerMap = (1..=3)
            .map(|i| (i, format!("127.73.35.{i}").parse().unwrap()))
            .collect();
        node.start(
            root.join("state"),
            "network".into(),
            id,
            members[&id],
            id == 1,
            Arc::new(move || members.clone().into()),
        )
        .unwrap();
        let management = Arc::<crate::management_rpc::ManagementGate>::default();
        let owner = Coordinator {
            rolls: node.rollouts.clone(),
            management: management.clone(),
            updater: uid(),
        };
        let ready = Arc::new(AtomicBool::new(true));
        let listener = UnixListener::bind(root.join("agent.sock")).unwrap();
        let path = root.clone();
        let flag = ready.clone();
        let agent = tokio::spawn(async move {
            owner
                .run(path, listener, async move |_| flag.load(Ordering::Relaxed))
                .await;
        });
        Self {
            root,
            node,
            agent,
            ready,
            management,
        }
    }

    fn updater(&self) -> File {
        let file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.root.join("lock"))
            .unwrap();
        file.try_lock().unwrap();
        file
    }

    async fn query(&self, query: Query) -> Reply {
        let path = self.root.join("agent.sock");
        tokio::task::spawn_blocking(move || consult_at(&path, uid(), query))
            .await
            .unwrap()
            .unwrap()
    }

    fn view(&self) -> Option<View> {
        *self.node.rollouts.subscribe().borrow()
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        self.agent.abort();
        self.node.stop();
    }
}

fn attempt(id: u8) -> Attempt {
    Attempt {
        nonce: [id; 16],
        archive: [id; 32],
        release: Release {
            manifest: [5; 32],
            version: [1, 0, 1],
        },
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn racing_updaters_wait_for_health_and_a_durable_outcome() {
    let tmp = tempfile::tempdir().unwrap();
    let hosts = [
        Host::launch(tmp.path(), 1),
        Host::launch(tmp.path(), 2),
        Host::launch(tmp.path(), 3),
    ];
    let mut locks = [Some(hosts[0].updater()), Some(hosts[1].updater())];
    let attempts = [attempt(1), attempt(2)];
    hosts[2].ready.store(false, Ordering::Relaxed);
    timeout(Duration::from_secs(25), async {
        while hosts[0].query(Query::Manual).await != Reply::Healthy {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(hosts[2].query(Query::Manual).await, Reply::Wait);
    let poll = async |i: usize| hosts[i].query(Query::Request(attempts[i])).await;
    timeout(Duration::from_secs(25), async {
        loop {
            assert_eq!(poll(0).await, Reply::Wait);
            assert_eq!(poll(1).await, Reply::Wait);
            if hosts
                .iter()
                .all(|h| h.view().is_some_and(|v| v.turn().is_some()))
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(180)).await;
        }
    })
    .await
    .unwrap();
    let reservation = hosts[0].view().unwrap().turn().unwrap();
    let winner = reservation.owner as usize - 1;
    let other = 1 - winner;
    assert_eq!(reservation.attempt, attempts[winner]);
    assert!(!reservation.granted);
    let host = &hosts[winner];
    let reservation_view = host.view().unwrap();
    let deploy = host.management.lock().await;
    for _ in 0..7 {
        assert_eq!(poll(winner).await, Reply::Wait);
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert!(!host.view().unwrap().turn().unwrap().granted);
    hosts[2].ready.store(true, Ordering::Relaxed);
    timeout(Duration::from_secs(15), async {
        while !host.view().unwrap().turn().unwrap().granted {
            assert_eq!(poll(winner).await, Reply::Wait);
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(poll(other).await, Reply::Wait);
    let granted = host.view().unwrap();
    let request = Query::Request(attempts[winner]);
    let stale = Preflight {
        reservation: reservation_view,
        started: Instant::now() - START_WINDOW,
    };
    assert_eq!(decision(&granted, &request, Some(stale)), Reply::Retry);
    assert_eq!(decision(&granted, &request, None), Reply::Retry);
    // Finishing an activation must still work after the agent restarts.
    assert_eq!(
        decision(&granted, &Query::Verify(attempts[winner]), None),
        Reply::Healthy
    );
    drop(deploy);
    timeout(Duration::from_secs(5), async {
        while poll(winner).await != Reply::Granted {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .unwrap();
    assert!(host.management.try_lock().is_err());
    assert_eq!(host.query(Query::Verify(attempt(9))).await, Reply::Wait);
    let marker = attempts[winner];
    locks[winner]
        .as_mut()
        .unwrap()
        .write_all(&marker.nonce)
        .unwrap();
    symlink(hex::encode(marker.archive), host.root.join("current")).unwrap();
    assert_eq!(host.query(Query::Verify(marker)).await, Reply::Healthy);
    fs::write(host.root.join("pending.json"), b"interrupted").unwrap();
    drop(locks[winner].take());
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(poll(other).await, Reply::Wait);
    assert!(host.view().unwrap().turn().unwrap().granted);
    fs::remove_file(host.root.join("pending.json")).unwrap();
    timeout(Duration::from_secs(20), async {
        loop {
            if poll(other).await == Reply::Granted {
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .unwrap();
    let failed = &hosts[other];
    locks[other]
        .as_mut()
        .unwrap()
        .write_all(&attempts[other].nonce)
        .unwrap();
    symlink("previous", failed.root.join("current")).unwrap();
    drop(locks[other].take());
    timeout(Duration::from_secs(10), async {
        while poll(winner).await != Reply::Blocked {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .unwrap();
}

#[test]
fn only_intentional_idle_and_healthy_deployments_pass_readiness() {
    use tako_core::ProjectState::*;
    assert!(replicas_ready(Idle, 0, 0));
    assert!(replicas_ready(Running, 2, 2));
    assert!(!replicas_ready(Running, 2, 1));
    assert!(!replicas_ready(Running, 0, 0));
    assert!(!replicas_ready(Idle, 1, 0));
    for state in [Deploying, Stopped, Error] {
        assert!(!replicas_ready(state, 0, 1));
    }
}
