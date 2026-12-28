//! Real subprocess test. Each broker binds only a separate Linux loopback address.
#![cfg(target_os = "linux")]
use parking_lot::RwLock;
use std::{sync::Arc, time::Duration};
use tako_broker::{Broker, PeerMap};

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
    for n in &nodes {
        n.stop();
    }
}
