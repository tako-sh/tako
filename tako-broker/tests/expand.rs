//! Real subprocess test. Each broker binds only a separate Linux loopback address.
#![cfg(target_os = "linux")]
use parking_lot::RwLock;
use std::{sync::Arc, time::Duration};
use tako_broker::{Broker, PeerMap, stream::Stream};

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
    let nodes = [Broker::default(), Broker::default(), Broker::default()];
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
                Arc::new(move || view.read().clone()),
            )
            .unwrap();
    };
    start(1);
    nodes[0].ensure().await.unwrap();
    let kv = nodes[0].bus.namespace("sessions");
    kv.ensure().unwrap();
    kv.append("hello", b"world".to_vec(), None, None).unwrap();
    let wf = nodes[0].bus.workflows("deploy");
    wf.ensure().unwrap();
    assert_eq!(wf.append("tx", vec![1], Some(0), None).unwrap(), 1);
    let err = wf.append("tx", vec![2], Some(0), None).unwrap_err();
    assert!(tako_broker::stream::conflict(&err));
    start(2);
    nodes[1].ensure().await.unwrap();
    assert_eq!(nodes[1].status().hosts, [1]);
    start(3);
    for i in 0..80 {
        if nodes
            .iter()
            .all(|n| n.status().hosts.len() == 3 && n.status().online)
        {
            break;
        }
        if i % 5 == 0 {
            eprintln!(
                "{:?}",
                nodes
                    .iter()
                    .map(|n| serde_json::to_string(&n.status()).unwrap())
                    .collect::<Vec<_>>()
            );
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    for n in &nodes {
        assert!(
            n.status().online,
            "{}",
            serde_json::to_string(&n.status()).unwrap()
        );
        assert_eq!(n.status().hosts.len(), 3);
        assert_eq!(
            n.bus
                .namespace("sessions")
                .last("hello")
                .unwrap()
                .unwrap()
                .bytes,
            b"world"
        );
        assert_eq!(
            n.bus.workflows("deploy").next(1).unwrap().unwrap().bytes,
            [1]
        );
    }
    assert_eq!(nodes[1].report().await.probe_replicas, Some(3));
    nodes[0].stop();
    for _ in 0..45 {
        tokio::time::sleep(Duration::from_millis(300)).await;
        if nodes[1]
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
            .bus
            .namespace("sessions")
            .last("after")
            .unwrap()
            .unwrap()
            .bytes,
        [1]
    );
    let log = nodes[2].bus.workflows("deploy");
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
    while nodes[2].report().await.probe_replicas.unwrap_or(0) >= 2 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "health still reports quorum"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let recovered = Broker::default();
    let peers = peers.clone();
    recovered
        .start(
            root.path().join("2"),
            "test".into(),
            2,
            "127.73.0.2".parse().unwrap(),
            false,
            Arc::new(move || peers.read().clone()),
        )
        .unwrap();
    recovered.ensure().await.unwrap();
    assert_eq!(
        wait_for_record(&recovered.bus.workflows("deploy"), 2).await,
        [2]
    );
    recovered.stop();
    nodes[2].stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires nats-server in PATH"]
async fn many_small_apps_and_restart() {
    let root = tempfile::tempdir().unwrap();
    let start = || {
        let b = Broker::default();
        let ip = "::1".parse().unwrap();
        b.start(
            root.path().join("broker"),
            "many".into(),
            1,
            ip,
            true,
            Arc::new(move || [(1, ip)].into()),
        )
        .unwrap();
        b
    };
    let broker = start();
    broker.ensure().await.unwrap();
    for n in 0..64 {
        let app = format!("project{n}/prod");
        broker.bus.workflows(&app).ensure().unwrap();
        broker.bus.namespace(&app).ensure().unwrap();
    }
    let wf = broker.bus.workflows("project0/prod");
    for n in 0..10 {
        assert_eq!(
            wf.append("commit", vec![n; 1024 * 1024], Some(n as u64), None)
                .unwrap(),
            u64::from(n) + 1
        );
    }
    let config = root.path().join("broker/generation-1/server.conf");
    let stamp = std::fs::metadata(&config).unwrap().modified().unwrap();
    tokio::time::sleep(Duration::from_secs(12)).await;
    assert_eq!(
        stamp,
        std::fs::metadata(&config).unwrap().modified().unwrap()
    );
    let successor = start();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!successor.status().online);
    assert!(broker.status().online);
    broker.stop();
    drop(broker);
    let broker = successor;
    broker.ensure().await.unwrap();
    assert_eq!(broker.bus.stream_names().unwrap().len(), 128);
    let wf = broker.bus.workflows("project0/prod");
    assert_eq!(wf.next(10).unwrap().unwrap().bytes, vec![9; 1024 * 1024]);
    broker.stop();
}
