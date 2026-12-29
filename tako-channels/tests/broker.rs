//! Exercise the real local agent boundary, with native JetStream replicas.
#![cfg(target_os = "linux")]

use std::{
    path::Path,
    time::{Duration, Instant},
};
use tako_broker::{Bus, testing::Cluster};
use tako_channels::{ChannelError, ChannelLifecycle, ChannelPublishPayload, ChannelStore, broker};
const APP: &str = "shop/production";
fn endpoint(root: &Path, id: &str, bus: Bus) -> ChannelStore {
    let path = root.join(format!("{id}.sock"));
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    tokio::spawn(broker::serve(listener, bus, || {}));
    ChannelStore::open_broker(path, APP.into(), false).unwrap()
}
fn payload(n: i32) -> ChannelPublishPayload {
    ChannelPublishPayload {
        r#type: "message".into(),
        data: serde_json::json!({"n":n}),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires nats-server"]
async fn replay_survives_leader_loss_and_live_events_stay_out_of_storage() {
    let root = tempfile::tempdir().unwrap();
    let mut cluster = Cluster::new(root.path(), 10, 3);
    cluster.start();
    let bus = cluster.connect(0);
    let stream = bus.channels(APP);
    let first = endpoint(root.path(), "one", bus.clone());
    first.publish_ephemeral("typing", &payload(1)).unwrap();
    assert!(bus.stream_names().unwrap().is_empty());
    let until = Instant::now() + Duration::from_secs(30);
    while let Err(e) = stream.ensure() {
        assert!(Instant::now() < until, "create: {e}");
        std::thread::sleep(Duration::from_millis(100));
    }
    let leader = cluster.leader(&bus, &stream, 3);
    let other = cluster.connect((leader + 1) % 3);
    let second = endpoint(root.path(), "two", other.clone());
    let start = first.replay_cursor("a", None).unwrap().unwrap();
    let a = first.append("a", &payload(1)).unwrap();
    second.append("b", &payload(2)).unwrap();
    let b = second.append("a", &payload(3)).unwrap();
    assert_eq!(
        second.read_after("a", Some(start), 10).unwrap(),
        vec![a.clone(), b.clone()]
    );
    assert!(matches!(
        second.read_after("b", Some(start), 10),
        Err(ChannelError::StaleCursor)
    ));
    let (one, two) = std::thread::scope(|scope| {
        let one = scope.spawn(|| first.close("a").unwrap());
        let two = scope.spawn(|| second.close("a").unwrap());
        (one.join().unwrap(), two.join().unwrap())
    });
    assert_eq!(one.id, two.id);
    assert!(matches!(
        second.append("a", &payload(4)),
        Err(ChannelError::StreamClosed)
    ));
    cluster.kill(leader);
    let survivor = other.channels(APP);
    let until = Instant::now() + Duration::from_secs(25);
    while survivor.bounds().is_err() {
        assert!(Instant::now() < until);
        std::thread::sleep(Duration::from_millis(120));
    }
    assert_eq!(second.close_marker("a").unwrap(), Some(one.clone()));
    assert_eq!(
        second
            .read_after("a", Some(a.id.parse().unwrap()), 20)
            .unwrap(),
        vec![b, one]
    );
    let life = ChannelLifecycle {
        replay_window_ms: 40,
        ..Default::default()
    };
    let empty = second.replay_cursor("short", None).unwrap().unwrap();
    second
        .append_with_lifecycle("short", &payload(7), Some(&life))
        .unwrap();
    std::thread::sleep(Duration::from_millis(150));
    assert!(matches!(
        second.replay_cursor("short", Some(empty)),
        Err(ChannelError::StaleCursor)
    ));
    second
        .append_with_lifecycle("short", &payload(8), Some(&ChannelLifecycle::default()))
        .unwrap();
    assert_eq!(second.read_after("short", None, 10).unwrap().len(), 1);
    // Stream reads and writes can recover before the separate JetStream
    // metadata group elects a leader. Require both within the same deadline.
    let names = loop {
        match other.stream_names() {
            Ok(names) => break names,
            Err(err) => {
                assert!(Instant::now() < until, "metadata did not recover: {err}");
                std::thread::sleep(Duration::from_millis(120));
            }
        }
    };
    assert_eq!(names, vec![stream.name().to_string()]);
    assert!(Instant::now() < until, "broker recovery exceeded 25s");
    other.pause();
    assert!(second.append("b", &payload(9)).is_err());
    assert!(
        second
            .publish_ephemeral("typing", &payload(10))
            .unwrap()
            .id
            .is_empty()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires nats-server"]
async fn store_replay_is_scoped_and_partial_trims_never_rewind_the_floor() {
    use serde_json::json;
    use tako_channels::{TrustedPublication, live_store::store_scope};
    let root = tempfile::tempdir().unwrap();
    let mut cluster = Cluster::new(root.path(), 11, 1);
    cluster.start();
    let bus = cluster.connect(0);
    let store = endpoint(root.path(), "stores", bus.clone());
    let params = json!({"order":42});
    let channel = "tako.store:orders";
    let key = store_scope(channel, &params);
    let before = store.replay_cursor(&key, None).unwrap();
    let notification = json!({"type":"tako.store.invalidate","data":{},"scopeParams":params});
    let publish = TrustedPublication::parse(channel, &json!({}), notification.clone()).unwrap();
    let sent = store.publish_trusted(&publish).unwrap();
    let peer = endpoint(root.path(), "peer", bus.clone());
    let messages = peer.read_after(&key, before, 10).unwrap();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].id, sent.id);
    assert_eq!(messages[0].data, json!({}));
    assert!(
        peer.read_after(&store_scope(channel, &json!({"order":41})), None, 10)
            .unwrap()
            .is_empty()
    );
    let mut invalid = notification;
    invalid["lifecycle"] = json!({"ephemeral":true});
    assert!(TrustedPublication::parse(channel, &json!({}), invalid).is_err());

    let initial = store.replay_cursor("retention", None).unwrap();
    let first = store.append("retention", &payload(0)).unwrap();
    let second = store.append("retention", &payload(1)).unwrap();
    let stream = bus.channels(APP);
    // Trim while both messages are still inside the replay window. The peer
    // must recover the floor from the surviving record, not from its clock.
    use sha2::Digest;
    let subject = hex::encode(sha2::Sha256::digest(b"retention"));
    let second_seq = stream.last(&subject).unwrap().unwrap().seq;
    stream.trim_room(&subject, second_seq).unwrap();
    assert_eq!(
        stream.next_for(&subject, 1).unwrap().unwrap().seq,
        second_seq
    );
    assert!(matches!(
        peer.replay_cursor("retention", initial),
        Err(ChannelError::StaleCursor)
    ));
    assert!(matches!(
        peer.read_after("retention", initial, 10),
        Err(ChannelError::StaleCursor)
    ));
    assert_eq!(
        peer.read_after("retention", Some(first.id.parse().unwrap()), 10)
            .unwrap(),
        vec![second]
    );
    assert_eq!(peer.read_after(&key, before, 10).unwrap(), messages);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires nats-server"]
async fn replay_at_capacity_preserves_history_and_other_services() {
    let root = tempfile::tempdir().unwrap();
    let mut cluster = Cluster::new(root.path(), 12, 1);
    cluster.start();
    let bus = cluster.connect(0);
    let store = endpoint(root.path(), "capacity", bus.clone());
    let kv = bus.namespace("cache");
    let runs = bus.workflows(APP);
    for stream in [&kv, &runs] {
        stream.ensure().unwrap();
        stream
            .append("sentinel", b"protected".to_vec(), None, None)
            .unwrap();
    }
    let first = store.append("large", &payload(0)).unwrap();
    let large = ChannelPublishPayload {
        r#type: "blob".into(),
        data: serde_json::json!("x".repeat(512 << 10)),
    };
    let mut count = 0;
    while count < 70 && store.append("large", &large).is_ok() {
        count += 1;
    }
    assert!((60..64).contains(&count), "accepted {count} messages");
    let stream = bus.channels(APP);
    assert_eq!(
        bus.inspect(stream.name()).unwrap()["config"]["max_bytes"],
        tako_broker::stream::REPLAY_LIMIT
    );
    assert_eq!(store.read_after("large", None, 1).unwrap(), vec![first]);
    assert_eq!(store.read_after("large", None, 15).unwrap().len(), 15);
    for stream in [&kv, &runs] {
        assert_eq!(
            stream.last("sentinel").unwrap().unwrap().bytes,
            b"protected"
        );
        stream.append("more", b"ok".to_vec(), None, None).unwrap();
    }
}
