//! Real subprocess test. Each broker binds only a separate Linux loopback address.
#![cfg(target_os = "linux")]
use parking_lot::RwLock;
use std::{sync::Arc, time::Duration};
use tako_broker::{Brokers, PeerMap, stream::Stream};

// stop() signals the workers. Keep their files until the owner lease
// confirms the control loop and the NATS process have both exited.
async fn wait_for_shutdown(root: &std::path::Path, owners: &[&str]) {
    tokio::time::timeout(Duration::from_secs(15), async {
        for owner in owners {
            let lease = std::fs::File::open(root.join(owner).join("owner.lock")).unwrap();
            loop {
                match lease.try_lock() {
                    Ok(()) => break,
                    Err(std::fs::TryLockError::WouldBlock) => {
                        tokio::time::sleep(Duration::from_millis(25)).await
                    }
                    Err(error) => panic!("checking {owner} shutdown: {error}"),
                }
            }
        }
    })
    .await
    .expect("broker workers did not stop");
}

/// Stream elections are independent. A successful KV write does not
/// establish that the workflow leader has been elected yet.
async fn wait_for_record(stream: &Stream, sequence: u64) -> Vec<u8> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        match stream.next(sequence) {
            Ok(Some(record)) => {
                assert_eq!(record.seq, sequence);
                return record.bytes;
            }
            Ok(None) => panic!("acknowledged sequence {sequence} missing"),
            Err(error) if tokio::time::Instant::now() >= deadline => {
                panic!("stream leader unavailable: {error}")
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(250)).await,
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires nats-server and nats in PATH"]
async fn grow_while_preserving_data() {
    let root = tempfile::tempdir().unwrap();
    let nodes = [Brokers::default(), Brokers::default(), Brokers::default()];
    let peers = Arc::new(RwLock::new(PeerMap::new()));
    let start = |index: usize| {
        let ip = format!("127.73.0.{index}").parse().unwrap();
        let view = peers.clone();
        view.write().insert(index as u64, ip);
        nodes[index - 1]
            .start(
                root.path().join(index.to_string()),
                "test".into(),
                index as u64,
                ip,
                index == 1,
                Arc::new(move || view.read().clone().into()),
            )
            .unwrap();
    };
    start(1);
    nodes[0].primary().ensure().await.unwrap();
    assert_eq!(nodes[0].dns_placements()["broker.tako"], [1]);
    let kv = nodes[0].primary().bus.namespace("sessions");
    kv.ensure().unwrap();
    kv.append("hello", b"world".to_vec(), None, None).unwrap();
    // Four 512 MiB reservations plus sessions exceed 6 GiB once
    // replicated. Keep the payloads small to exercise quotas, not disk IO.
    for i in 0..4 {
        let stream = nodes[0].primary().bus.namespace(&format!("large{i}"));
        stream.ensure().unwrap();
        stream.grow_for_test(6).unwrap();
        stream.append("key", vec![i], None, None).unwrap();
    }
    let wf = nodes[0].primary().bus.workflows("deploy");
    wf.ensure().unwrap();
    assert_eq!(wf.append("tx", vec![1], Some(0), None).unwrap(), 1);
    let err = wf.append("tx", vec![2], Some(0), None).unwrap_err();
    assert!(tako_broker::stream::conflict(&err));
    // Fill the 8 GiB workflow account. The deployment and health stream
    // each reserve 8 MiB, then 16 .. 1024 MiB and three 2 GiB streams.
    let bus = &nodes[0].primary().bus;
    for i in 1..=10 {
        let stream = bus.workflows(&format!("reserved{i}"));
        stream.ensure().unwrap();
        stream.grow_for_test(i.min(8)).unwrap();
        stream.append("tx", vec![i], Some(0), None).unwrap();
    }
    assert!(bus.workflows("overflow").ensure().is_err());
    // A transient failure to read the network projection must fence the
    // agent, without terminating the already serving database process.
    let saved = std::mem::take(&mut *peers.write());
    tokio::time::timeout(Duration::from_secs(5), async {
        while nodes[0].primary().bus.online() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
    tokio::net::TcpStream::connect("127.73.0.1:9852")
        .await
        .unwrap();
    *peers.write() = saved;
    nodes[0].primary().ensure().await.unwrap();
    assert_eq!(kv.last("hello").unwrap().unwrap().bytes, b"world");
    start(2);
    nodes[1].primary().ensure().await.unwrap();
    assert_eq!(nodes[1].primary().status().hosts, [1]);
    assert_eq!(nodes[1].dns_placements()["broker.tako"], [1]);
    // Raft can promote both learners even if JetStream cannot start on
    // one of them. Leave the original generation live until it can.
    let blocked = std::net::TcpListener::bind("127.73.0.3:9852").unwrap();
    start(3);
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let status = nodes[0].primary().status();
            if status.voters.len() == 3
                && nodes[2]
                    .primary()
                    .status()
                    .error
                    .is_some_and(|e| e.contains("nats-server exited"))
            {
                assert!(status.online);
                assert_eq!(status.hosts, [1]);
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap();
    kv.append("during", vec![42], None, None).unwrap();
    drop(blocked);
    for i in 0..80 {
        if nodes
            .iter()
            .all(|n| n.primary().status().hosts.len() == 3 && n.primary().status().online)
        {
            break;
        }
        if i % 5 == 0 {
            eprintln!(
                "{:?}",
                nodes
                    .iter()
                    .map(|n| serde_json::to_string(&n.primary().status()).unwrap())
                    .collect::<Vec<_>>()
            );
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    for n in &nodes {
        assert!(
            n.primary().status().online,
            "{}",
            serde_json::to_string(&n.primary().status()).unwrap()
        );
        assert_eq!(n.primary().status().hosts.len(), 3);
        assert_eq!(
            n.primary()
                .bus
                .namespace("sessions")
                .last("during")
                .unwrap()
                .unwrap()
                .bytes,
            [42]
        );
        for i in 0..4 {
            let stream = n.primary().bus.namespace(&format!("large{i}"));
            assert_eq!(wait_for_record(&stream, 1).await, [i]);
        }
        assert_eq!(n.dns_placements()["broker.tako"], [1, 2, 3]);
        assert_eq!(
            n.primary()
                .bus
                .namespace("sessions")
                .last("hello")
                .unwrap()
                .unwrap()
                .bytes,
            b"world"
        );
        assert_eq!(
            n.primary()
                .bus
                .workflows("deploy")
                .next(1)
                .unwrap()
                .unwrap()
                .bytes,
            [1]
        );
    }
    assert_eq!(nodes[1].primary().report().await.probe_replicas, Some(3));
    nodes[0].stop();
    for _ in 0..45 {
        tokio::time::sleep(Duration::from_millis(300)).await;
        if nodes[1]
            .primary()
            .bus
            .namespace("sessions")
            .append("after", vec![1], None, None)
            .is_ok()
        {
            break;
        }
    }
    assert_eq!(
        nodes[2]
            .primary()
            .bus
            .namespace("sessions")
            .last("after")
            .unwrap()
            .unwrap()
            .bytes,
        [1]
    );
    let log = nodes[2].primary().bus.workflows("deploy");
    assert_eq!(wait_for_record(&log, 1).await, [1]);
    assert_eq!(log.append("tx", vec![2], Some(1), None).unwrap(), 2);
    nodes[1].stop();
    tokio::time::sleep(Duration::from_secs(2)).await;
    // A lone survivor may accept bytes into its log but must never
    // acknowledge a commit until another replica returns.
    assert!(log.append("tx", vec![3], Some(2), None).is_err());
    // The independent health stream can take an election timeout to notice
    // both failures. The write above must already have failed regardless.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while nodes[2]
        .primary()
        .report()
        .await
        .probe_replicas
        .unwrap_or(0)
        >= 2
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "health still reports quorum"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let recovered = Brokers::default();
    let peers = peers.clone();
    recovered
        .start(
            root.path().join("2"),
            "test".into(),
            2,
            "127.73.0.2".parse().unwrap(),
            false,
            Arc::new(move || peers.read().clone().into()),
        )
        .unwrap();
    recovered.primary().ensure().await.unwrap();
    assert_eq!(
        wait_for_record(&recovered.primary().bus.workflows("deploy"), 2).await,
        [2]
    );
    recovered.stop();
    nodes[2].stop();
    wait_for_shutdown(root.path(), &["1", "2", "3"]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires nats-server in PATH"]
async fn many_small_apps_and_restart() {
    let root = tempfile::tempdir().unwrap();
    let start = || {
        let b = Brokers::default();
        let ip = "::1".parse().unwrap();
        b.start(
            root.path().join("broker"),
            "many".into(),
            1,
            ip,
            true,
            Arc::new(move || PeerMap::from([(1, ip)]).into()),
        )
        .unwrap();
        b
    };
    let broker = start();
    broker.primary().ensure().await.unwrap();
    for n in 0..64 {
        let app = format!("project{n}/prod");
        broker.primary().bus.workflows(&app).ensure().unwrap();
        broker.primary().bus.namespace(&app).ensure().unwrap();
    }
    let wf = broker.primary().bus.workflows("project0/prod");
    for n in 0..10 {
        assert_eq!(
            wf.append("commit", vec![n; 1024 * 1024], Some(n as u64), None)
                .unwrap(),
            u64::from(n) + 1
        );
    }
    let config = root.path().join("broker/broker-0/generation-1/server.conf");
    let stamp = std::fs::metadata(&config).unwrap().modified().unwrap();
    tokio::time::sleep(Duration::from_secs(12)).await;
    assert_eq!(
        stamp,
        std::fs::metadata(&config).unwrap().modified().unwrap()
    );
    let successor = start();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!successor.primary().status().online);
    assert!(broker.primary().status().online);
    broker.stop();
    drop(broker);
    let broker = successor;
    broker.primary().ensure().await.unwrap();
    assert_eq!(broker.primary().bus.stream_names().unwrap().len(), 129);
    let wf = broker.primary().bus.workflows("project0/prod");
    assert_eq!(wf.next(10).unwrap().unwrap().bytes, vec![9; 1024 * 1024]);
    broker.stop();
    wait_for_shutdown(root.path(), &["broker"]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires nats-server in PATH"]
async fn replace_revoked_voter_and_rebuild_the_third_replica() {
    use tako_broker::Membership;
    let root = tempfile::tempdir().unwrap();
    let members = Arc::new(RwLock::new(Membership::default()));
    let start = |id: u64| {
        let node = Brokers::default();
        let ip = format!("127.74.1.{id}").parse().unwrap();
        let view = members.clone();
        view.write().peers.insert(id, ip);
        node.start(
            root.path().join(id.to_string()),
            "repair".into(),
            id,
            ip,
            id == 1,
            Arc::new(move || view.read().clone()),
        )
        .unwrap();
        node
    };
    let one = start(1);
    let two = start(2);
    let three = start(3);
    let ready = |node: Brokers, id: u64| async move {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(65);
        loop {
            let s = node.primary().status();
            if s.voters.len() == 3
                && s.voters.contains(&id)
                && node.rollouts.subscribe().borrow().is_some_and(|v| v.stable)
            {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "unstable voters {:?} hosts {:?} error {:?}",
                s.voters,
                s.hosts,
                s.error
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    };
    ready(one.clone(), 3).await;
    one.primary().ensure().await.unwrap();
    let stream = one.primary().bus.workflows("orders");
    stream.ensure().unwrap();
    stream.append("commit", vec![42], Some(0), None).unwrap();
    three.stop();
    members.write().peers.remove(&3);
    // A replacement can vote before its JetStream process even starts.
    let blocked = std::net::TcpListener::bind("127.74.1.4:9852").unwrap();
    let four = start(4);
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(one.primary().status().voters.contains(&3));
    // The target is offline. The survivors can commit its retirement but
    // cannot approve a competing removal before the replacement joins.
    one.confirm(tako_broker::Decision::Retire(3)).await.unwrap();
    assert!(two.confirm(tako_broker::Decision::Retire(1)).await.is_err());
    members.write().revoked.insert(3);
    tokio::time::timeout(Duration::from_secs(30), async {
        while two.primary().status().hosts != [1, 2, 4] {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap();
    assert!(two.confirm(tako_broker::Decision::Retire(1)).await.is_err());
    assert!(!two.rollouts.subscribe().borrow().unwrap().stable);
    drop(blocked);
    ready(four.clone(), 4).await;
    assert_eq!(four.primary().status().hosts, [1, 2, 4]);
    four.confirm(tako_broker::Decision::Retire(1))
        .await
        .unwrap();
    one.stop();
    assert_eq!(
        wait_for_record(&four.primary().bus.workflows("orders"), 1).await,
        [42]
    );
    two.stop();
    four.stop();
    wait_for_shutdown(root.path(), &["1", "2", "3", "4"]).await;
}
