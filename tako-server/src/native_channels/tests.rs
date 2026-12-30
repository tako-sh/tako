use super::*;
use super::{
    broker::{Broker, Command},
    ipc::{Notice, Reply, Request, Response},
    peer::{Frame, Hello},
    wire::{Budget, MAX_FRAME},
};
use crate::channels::ChannelTarget;
use crate::channels::test_replay::{TestReplay, target_at};
use std::{
    collections::BTreeMap,
    net::IpAddr,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};
use tako_channels::{
    ChannelEvent, ChannelEventId, ChannelMessage, ChannelPublication, ChannelPublishPayload,
    ChannelStore,
};
use tako_network::{
    DeviceId, DeviceKind, LocalDeviceKeys, Member, MemberKind, NetworkId, Permissions, ProjectEnv,
    ServerInfo,
};
use tokio::{
    io::AsyncWriteExt,
    sync::{oneshot, watch},
    task::JoinSet,
};

mod ephemeral;

fn remote_id() -> DeviceId {
    "11".repeat(32).parse().unwrap()
}
fn local_id() -> DeviceId {
    "00".repeat(32).parse().unwrap()
}
fn app() -> ProjectEnv {
    "chat/production".parse().unwrap()
}
fn payload(n: usize) -> ChannelPublishPayload {
    ChannelPublishPayload {
        r#type: "update".into(),
        data: serde_json::json!(n),
    }
}
fn member(network: &NetworkId, keys: &LocalDeviceKeys) -> Member {
    let request = keys
        .enrollment_request(
            Some(network.clone()),
            DeviceKind::Server,
            "server".parse().unwrap(),
        )
        .unwrap();
    let device_id = request.device_id.clone().unwrap();
    let mut member = Member {
        network_id: network.clone(),
        device_id: device_id.clone(),
        kind: MemberKind::Server(ServerInfo {
            wireguard_endpoint: "127.0.0.1:51820".parse().unwrap(),
            ssh_host_key: keys.ssh_public_key().unwrap(),
            ssh_port: 22,
            https_port: 443,
            https_certificate_pem: None,
            https_spki_sha256: None,
        }),
        request,
        permissions: Permissions::Full,
        approved_by: None,
        independent_root: true,
        wg_verified: true,
        created_at: 1,
        sequence: 1,
        expires_at: None,
        client: None,
        signed_by: device_id.clone(),
        signature: String::new(),
    };
    member.sign(keys, device_id).unwrap();
    member
}
fn identities() -> (NetworkId, LocalDeviceKeys, LocalDeviceKeys, Member, Member) {
    let net = NetworkId::random().unwrap();
    let a = LocalDeviceKeys::generate().unwrap();
    let b = LocalDeviceKeys::generate().unwrap();
    let ma = member(&net, &a);
    let mb = member(&net, &b);
    if ma.device_id < mb.device_id {
        (net, a, b, ma, mb)
    } else {
        (net, b, a, mb, ma)
    }
}
async fn handshake_case(
    wrong_key: bool,
    wrong_network: bool,
    wrong_ip: bool,
    laptop: bool,
) -> (bool, bool) {
    let (net, a, b, ma, mut mb) = identities();
    if laptop {
        mb.kind = MemberKind::Laptop;
    }
    let rogue = LocalDeviceKeys::generate().unwrap();
    let other_net = NetworkId::random().unwrap();
    let ra = BTreeMap::from([(mb.device_id.clone(), mb.clone())]);
    let rb = BTreeMap::from([(ma.device_id.clone(), ma.clone())]);
    let (mut x, mut y) = tokio::io::duplex(32 * 1024);
    let ip_a = IpAddr::V6(net.address(&ma.request.wg_public_key));
    let ip_b = if wrong_ip {
        "::1".parse().unwrap()
    } else {
        IpAddr::V6(net.address(&mb.request.wg_public_key))
    };
    let (left, right) = tokio::join!(
        peer::authenticate(
            &mut x,
            &net,
            &ma.device_id,
            &a,
            &ra,
            ip_b,
            Some(&mb.device_id)
        ),
        peer::authenticate(
            &mut y,
            if wrong_network { &other_net } else { &net },
            &mb.device_id,
            if wrong_key { &rogue } else { &b },
            &rb,
            ip_a,
            None
        ),
    );
    (left.is_ok(), right.is_ok())
}
#[tokio::test]
async fn mutually_authenticates_real_duplex() {
    assert_eq!(
        handshake_case(false, false, false, false).await,
        (true, true)
    );
}
#[tokio::test]
async fn denies_wrong_key_network_ip_and_server_role() {
    for flags in [
        (true, false, false, false),
        (false, true, false, false),
        (false, false, true, false),
        (false, false, false, true),
    ] {
        assert!(!handshake_case(flags.0, flags.1, flags.2, flags.3).await.0);
    }
}
#[tokio::test]
async fn captured_signature_cannot_answer_fresh_connection_challenge() {
    let (net, a, b, ma, mb) = identities();
    let roster = BTreeMap::from([(mb.device_id.clone(), mb.clone())]);
    let mut captured = None;
    for replay in [false, true] {
        let (mut honest, mut attacker) = tokio::io::duplex(32 * 1024);
        let ip = IpAddr::V6(net.address(&mb.request.wg_public_key));
        let attempt = peer::authenticate(
            &mut honest,
            &net,
            &ma.device_id,
            &a,
            &roster,
            ip,
            Some(&mb.device_id),
        );
        let malicious = async {
            let budget = Budget::new(8192);
            let hello: Hello = wire::read(&mut attacker, &budget).await.unwrap().value;
            let remote = Hello {
                network: net.clone(),
                server: mb.device_id.clone(),
                challenge: [7; 32],
            };
            wire::write(&mut attacker, &remote).await.unwrap();
            let _: serde_json::Value = wire::read(&mut attacker, &budget).await.unwrap().value;
            let signature = if replay {
                captured.clone().unwrap()
            } else {
                b.sign(
                    peer::NAMESPACE,
                    &peer::transcript(&hello, &remote, "acceptor").unwrap(),
                )
                .unwrap()
            };
            wire::write(&mut attacker, &serde_json::json!({"signature":signature}))
                .await
                .unwrap();
            signature
        };
        let (result, signature) = tokio::join!(attempt, malicious);
        assert_eq!(result.is_ok(), !replay);
        captured = Some(signature);
    }
}
#[test]
fn signatures_bind_both_identities_challenges_network_and_direction() {
    let (net, a, _, ma, mb) = identities();
    let hello = Hello {
        network: net.clone(),
        server: ma.device_id.clone(),
        challenge: [1; 32],
    };
    let other = Hello {
        network: net,
        server: mb.device_id,
        challenge: [2; 32],
    };
    let bytes = peer::transcript(&hello, &other, "dialer").unwrap();
    let signature = a.sign(peer::NAMESPACE, &bytes).unwrap();
    let key = ma.request;
    peer::verify(&key, &bytes, &signature).unwrap();
    let mut changed = hello.clone();
    changed.challenge[0] ^= 1;
    assert!(
        peer::verify(
            &key,
            &peer::transcript(&changed, &other, "dialer").unwrap(),
            &signature
        )
        .is_err()
    );
    changed = hello.clone();
    changed.network = NetworkId::random().unwrap();
    assert!(
        peer::verify(
            &key,
            &peer::transcript(&changed, &other, "dialer").unwrap(),
            &signature
        )
        .is_err()
    );
    assert!(
        peer::verify(
            &key,
            &peer::transcript(&hello, &other, "acceptor").unwrap(),
            &signature
        )
        .is_err()
    );
    assert!(
        peer::verify(
            &key,
            &peer::transcript(&other, &hello, "dialer").unwrap(),
            &signature
        )
        .is_err()
    );
}
#[tokio::test]
async fn unregister_drops_channel_writer_and_live_registration() {
    let mut broker = Broker::new(Budget::new(8 * MAX_FRAME), local_id());
    let target = ChannelTarget::Broker {
        socket: Default::default(),
    };
    broker
        .local(Request::Register { app: app(), target })
        .await
        .unwrap();
    let store = Arc::downgrade(&broker.apps[&app()].store);
    for _ in 0..2 {
        assert!(matches!(
            broker
                .local(Request::Unregister { app: app() })
                .await
                .unwrap(),
            Reply::Response(Response::Ok)
        ));
    }
    assert!(broker.apps.is_empty());
    assert!(store.upgrade().is_none());
}

async fn new_broker() -> (TestReplay, Broker) {
    let replay = TestReplay::start(app().as_str());
    let broker = broker_for(&replay, local_id(), Budget::new(8 * MAX_FRAME)).await;
    (replay, broker)
}
/// A server's broker for the app, writing to its shared history.
async fn broker_for(replay: &TestReplay, local: DeviceId, notifications: Budget) -> Broker {
    let mut broker = Broker::new(notifications, local);
    assert!(matches!(
        broker
            .local(Request::Register {
                app: app(),
                target: replay.target()
            })
            .await
            .unwrap(),
        Reply::Response(Response::Ok)
    ));
    broker
}

async fn publish(broker: &mut Broker, n: usize) -> ChannelMessage {
    match broker
        .local(Request::Publish {
            app: app(),
            channel: "events".into(),
            payload: payload(n),
            ephemeral: false,
            lifecycle: None,
        })
        .await
        .unwrap()
    {
        Reply::Response(Response::Published { message }) => message,
        _ => panic!("publish rejected"),
    }
}
async fn current(store: &Arc<ChannelStore>, message: &ChannelMessage) {
    let cursor = message.id.parse().ok();
    assert_eq!(
        store.replay_cursor_async("events", cursor).await.unwrap(),
        cursor,
        "the shared history keeps every committed cursor"
    );
}
async fn rows(store: &Arc<ChannelStore>) -> Vec<ChannelMessage> {
    store.read_after_async("events", None, 100).await.unwrap()
}
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires nats-server"]
async fn jetstream_registration_keeps_the_agent_endpoint_private() {
    use crate::state_store::{STATE_FILE, StateStore};
    let root = tempfile::tempdir().unwrap();
    let state = StateStore::open(root.path().join(STATE_FILE), [7; 32]).unwrap();
    let mut cluster = tako_broker::testing::Cluster::new(root.path(), 13, 1);
    cluster.start();
    let bus = cluster.connect(0);
    let listener = tokio::net::UnixListener::bind(state.replay_socket()).unwrap();
    let task = tokio::spawn(tako_channels::broker::serve(listener, bus.clone(), || {}));
    let target = ChannelTarget::for_app(&state, app().as_str()).unwrap();
    let reader = Arc::new(target.open_store(&app(), true, None).unwrap());
    let mut agent = Broker::new(Budget::new(8 * MAX_FRAME), local_id());
    agent.replay_socket = root.path().join("replay.sock");

    let registration = serde_json::to_value(Request::Register { app: app(), target }).unwrap();
    assert_eq!(
        registration["target"],
        serde_json::json!({"kind": "broker"})
    );
    let mut forged = registration.clone();
    forged["target"]["socket"] = "/tmp/other.sock".into();
    assert!(serde_json::from_value::<Request>(forged).is_err());
    let reply = agent
        .local(serde_json::from_value(registration).unwrap())
        .await
        .unwrap();
    assert!(matches!(reply, Reply::Response(Response::Ok)));
    assert!(bus.stream_names().unwrap().is_empty());
    let published = publish(&mut agent, 1).await;
    assert_eq!(rows(&reader).await, vec![published]);
    assert_eq!(
        bus.stream_names().unwrap(),
        vec![bus.channels(app().as_str()).name()]
    );
    task.abort();
    task.await.unwrap_err();
    let live = agent
        .local(Request::Publish {
            app: app(),
            channel: "typing".into(),
            payload: payload(2),
            ephemeral: true,
            lifecycle: None,
        })
        .await
        .unwrap();
    assert!(
        matches!(live, Reply::Response(Response::Published { message }) if message.id.is_empty())
    );
}

#[tokio::test]
async fn fifo_commit_and_mesh_order_across_concurrent_local_duplex_publishers() {
    let (_temp, broker) = new_broker().await;
    let (_, _, _, _, mb) = identities();
    let (sender, mut outgoing) = wire::queue(Budget::new(16 * MAX_FRAME));
    broker.peers.lock().insert(mb.device_id, sender);
    let store = broker.apps[&app()].store.clone();
    let (commands, receiver) = broker::commands(128);
    let (_control, control_rx) = watch::channel(broker::Control::default());
    let (shutdown, shutdown_rx) = watch::channel(false);
    let actor = tokio::spawn(broker::run(broker, receiver, control_rx, shutdown_rx));
    let mut jobs = JoinSet::new();
    for n in 0..32 {
        let commands = commands.clone();
        jobs.spawn(async move {
            let (mut client, server) = tokio::io::duplex(8192);
            let task = tokio::spawn(ipc::serve(
                server,
                commands,
                Budget::new(MAX_FRAME),
                Budget::new(8 * MAX_FRAME),
            ));
            wire::write(
                &mut client,
                &Request::Publish {
                    app: app(),
                    channel: "events".into(),
                    payload: payload(n),
                    ephemeral: n % 2 == 0,
                    lifecycle: None,
                },
            )
            .await
            .unwrap();
            let response: Response = wire::read(&mut client, &Budget::new(MAX_FRAME))
                .await
                .unwrap()
                .value;
            task.await.unwrap().unwrap();
            assert!(matches!(response, Response::Published { .. }));
        });
    }
    while let Some(result) = jobs.join_next().await {
        result.unwrap();
    }
    let mut wakes = 0;
    let mut live_sequence = 0;
    for _ in 0..32 {
        let packet = outgoing.recv().await.unwrap();
        let frame: Frame = serde_json::from_slice(&packet.bytes).unwrap();
        let Frame::Publication {
            app: scope,
            publication,
        } = frame
        else {
            panic!("missing publication");
        };
        assert_eq!(scope, app());
        match publication {
            ChannelPublication::Event(event) => {
                assert!(event.ephemeral, "durable history travels as wake hints");
                live_sequence += 1;
                assert_eq!(event.id.sequence, live_sequence);
            }
            ChannelPublication::Wake { channel } => {
                assert_eq!(channel, "events");
                wakes += 1;
            }
        }
    }
    assert_eq!((wakes, live_sequence), (16, 16));
    let positions: Vec<i64> = rows(&store)
        .await
        .iter()
        // Replay ids are opaque; only their trailing position orders them.
        .map(|m| m.id.rsplit('.').next().unwrap().parse().unwrap())
        .collect();
    assert_eq!(positions, (1..=16).collect::<Vec<_>>());
    shutdown.send_replace(true);
    actor.await.unwrap().unwrap();
}
#[tokio::test]
async fn remote_publications_are_not_echoed_and_notified_without_repersisting() {
    let (replay, mut broker) = new_broker().await;
    // Another server's writer for the same app and history.
    let config = replay.target().config(&app());
    let source =
        tokio::task::spawn_blocking(move || Arc::new(ChannelStore::open_config(config).unwrap()))
            .await
            .unwrap();
    let mut publications = source.publications();
    let mut live_publications = source.ephemeral_publications();
    let (_, _, _, _, mb) = identities();
    let (sender, mut outgoing) = wire::queue(Budget::new(MAX_FRAME));
    broker.peers.lock().insert(mb.device_id, sender);
    let Reply::Subscription(mut notices) = broker
        .local(Request::Subscribe { app: app() })
        .await
        .unwrap()
    else {
        panic!()
    };
    for ephemeral in [false, true] {
        if ephemeral {
            source.publish_ephemeral("events", &payload(1)).unwrap();
        } else {
            source.append_async("events", &payload(1)).await.unwrap();
        }
        let publication = if ephemeral {
            ChannelPublication::Event(live_publications.recv().await.unwrap())
        } else {
            publications.recv().await.unwrap()
        };
        let frame = Frame::Publication {
            app: app(),
            publication,
        };
        broker.remote(&remote_id(), frame.clone()).await.unwrap();
        broker.remote(&remote_id(), frame).await.unwrap();
        let packet = notices.recv().await.unwrap();
        let Notice::Notification { notification } = serde_json::from_slice(&packet.bytes).unwrap()
        else {
            panic!()
        };
        if ephemeral {
            // A live event is delivered once.
            assert!(matches!(
                notification,
                Notification::Committed {
                    ephemeral: true,
                    ..
                }
            ));
        } else {
            // A wake is only a hint: a repeated one wakes readers again.
            assert!(matches!(notification, Notification::Wake { .. }));
            notices.recv().await.unwrap();
        }
        assert!(notices.try_recv().is_err());
    }
    assert!(outgoing.try_recv().is_err());
    assert_eq!(rows(&broker.apps[&app()].store).await.len(), 1);
}
#[tokio::test]
async fn closing_replicates_the_marker_once_and_closed_streams_reject_publishes() {
    let (_temp, mut broker) = new_broker().await;
    let (_, _, _, _, mb) = identities();
    let (sender, mut outgoing) = wire::queue(Budget::new(16 * MAX_FRAME));
    broker.peers.lock().insert(mb.device_id, sender);
    let Reply::Subscription(mut notices) = broker
        .local(Request::Subscribe { app: app() })
        .await
        .unwrap()
    else {
        panic!()
    };
    let sent = publish(&mut broker, 1).await;
    let close = ChannelPublishPayload {
        r#type: tako_channels::CLOSE_MESSAGE_TYPE.into(),
        data: serde_json::Value::Null,
    };
    let request = |payload: ChannelPublishPayload| Request::Publish {
        app: app(),
        channel: "events".into(),
        payload,
        ephemeral: false,
        lifecycle: None,
    };
    let Reply::Response(Response::Published { message: marker }) =
        broker.local(request(close.clone())).await.unwrap()
    else {
        panic!("close rejected")
    };
    assert!(tako_channels::is_close_marker(&marker));
    // Closing again returns the marker without committing, notifying, or
    // fencing replay.
    let Reply::Response(Response::Published { message: again }) =
        broker.local(request(close)).await.unwrap()
    else {
        panic!("repeated close rejected")
    };
    assert_eq!(again.id, marker.id);
    let mut notified = 0;
    while let Ok(packet) = notices.try_recv() {
        let Notice::Notification { notification } = serde_json::from_slice(&packet.bytes).unwrap()
        else {
            panic!()
        };
        assert!(matches!(notification, Notification::Committed { .. }));
        notified += 1;
    }
    assert_eq!(notified, 2);
    // Over IPC, a publish to the closed stream is answered by name.
    let (commands, receiver) = broker::commands(8);
    let (_control, control_rx) = watch::channel(broker::Control::default());
    let (shutdown, shutdown_rx) = watch::channel(false);
    let store = broker.apps[&app()].store.clone();
    let actor = tokio::spawn(broker::run(broker, receiver, control_rx, shutdown_rx));
    let (mut client, server) = tokio::io::duplex(8192);
    let task = tokio::spawn(ipc::serve(
        server,
        commands,
        Budget::new(MAX_FRAME),
        Budget::new(8 * MAX_FRAME),
    ));
    wire::write(&mut client, &request(payload(2)))
        .await
        .unwrap();
    let response: Response = wire::read(&mut client, &Budget::new(MAX_FRAME))
        .await
        .unwrap()
        .value;
    task.await.unwrap().unwrap();
    assert!(matches!(response, Response::StreamClosed));
    shutdown.send_replace(true);
    actor.await.unwrap().unwrap();

    // Peers were woken for the message and the marker, each exactly once.
    let mut woken = 0;
    while let Ok(packet) = outgoing.try_recv() {
        let Frame::Publication {
            publication: ChannelPublication::Wake { channel },
            ..
        } = serde_json::from_slice(&packet.bytes).unwrap()
        else {
            panic!("unexpected frame");
        };
        assert_eq!(channel, "events");
        woken += 1;
    }
    assert_eq!(woken, 2);
    // The broker fenced live delivery when it stopped; the history is intact.
    let retained = rows(&store).await;
    assert_eq!(
        retained
            .iter()
            .map(|message| (message.id.clone(), message.r#type.as_str()))
            .collect::<Vec<_>>(),
        vec![
            (sent.id, "update"),
            (marker.id, tako_channels::CLOSE_MESSAGE_TYPE)
        ]
    );
}
#[tokio::test]
async fn unknown_remote_app_never_creates_database_state() {
    let (replay, mut broker) = new_broker().await;
    let unknown: ProjectEnv = "unknown/production".parse().unwrap();
    for publication in [
        ChannelPublication::Wake {
            channel: "events".into(),
        },
        ChannelPublication::Event(ChannelEvent {
            id: ChannelEventId {
                origin: "remote".into(),
                sequence: 1,
            },
            channel: "events".into(),
            payload: payload(1),
            ephemeral: false,
        }),
    ] {
        broker
            .remote(
                &remote_id(),
                Frame::Publication {
                    app: unknown.clone(),
                    publication,
                },
            )
            .await
            .unwrap();
    }
    assert_eq!(broker.apps.len(), 1);
    let apps: i64 = replay
        .sql()
        .query_row("SELECT COUNT(*) FROM tako_replay_apps", ())
        .unwrap()
        .get(0)
        .unwrap();
    assert_eq!(apps, 1);
}
#[tokio::test]
async fn queue_overflow_commits_successfully_and_fences_live_subscribers() {
    let (_replay, mut broker) = new_broker().await;
    let first = publish(&mut broker, 1).await;
    let store = broker.apps[&app()].store.clone();
    let resets = store.resets("events");
    let (_, _, _, _, mb) = identities();
    let (sender, _blocked_receiver) = wire::queue(Budget::new(1));
    broker.peers.lock().insert(mb.device_id, sender);
    let second = publish(&mut broker, 2).await;
    assert!(resets.has_changed().unwrap());
    assert!(broker.peers.lock().is_empty());
    current(&store, &first).await;
    current(&store, &second).await;
    assert_eq!(rows(&store).await.len(), 2);
}
#[tokio::test]
async fn first_registration_after_restart_keeps_the_shared_history() {
    let (replay, mut broker) = new_broker().await;
    let before = publish(&mut broker, 1).await;
    drop(broker);
    let mut restarted = broker_for(&replay, local_id(), Budget::new(MAX_FRAME)).await;
    current(&restarted.apps[&app()].store, &before).await;
    let after = publish(&mut restarted, 2).await;
    let rows = rows(&restarted.apps[&app()].store).await;
    assert_eq!(
        rows.iter().map(|m| &m.id).collect::<Vec<_>>(),
        [&before.id, &after.id]
    );
}
#[tokio::test]
async fn control_disconnect_fences_live_delivery_and_rejects_old_generation() {
    let (_temp, mut broker) = new_broker().await;
    let before = publish(&mut broker, 1).await;
    let store = broker.apps[&app()].store.clone();
    let mut resets = store.resets("events");
    let (commands, receiver) = broker::commands(16);
    let (control, control_rx) = watch::channel(broker::Control::default());
    let (shutdown, shutdown_rx) = watch::channel(false);
    let actor = tokio::spawn(broker::run(broker, receiver, control_rx, shutdown_rx));
    control.send_replace(broker::Control {
        generation: 1,
        losses: BTreeMap::new(),
    });
    tokio::time::timeout(Duration::from_secs(3), resets.changed())
        .await
        .unwrap()
        .unwrap();
    current(&store, &before).await;
    let (_, _, _, _, mb) = identities();
    let (sender, _rx) = wire::queue(Budget::new(MAX_FRAME));
    let (reply, answer) = oneshot::channel();
    commands
        .send(Command::Attach {
            peer: mb.device_id,
            generation: 0,
            sender,
            reply,
        })
        .await
        .unwrap();
    assert!(!answer.await.unwrap());
    shutdown.send_replace(true);
    actor.await.unwrap().unwrap();
}
#[tokio::test]
async fn bounded_framing_and_global_queue_budget_release() {
    let (mut tx, mut rx) = tokio::io::duplex(64);
    tx.write_u32((MAX_FRAME + 1) as u32).await.unwrap();
    assert!(
        wire::read::<_, Frame>(&mut rx, &Budget::new(MAX_FRAME))
            .await
            .is_err()
    );
    let budget = Budget::new(100);
    let (a, mut ar) = wire::queue(budget.clone());
    let (b, mut br) = wire::queue(budget);
    a.send(&"x".repeat(60)).unwrap();
    assert!(b.send(&"x".repeat(60)).is_err());
    drop(ar.recv().await.unwrap());
    b.send(&"x".repeat(60)).unwrap();
    drop(br.recv().await.unwrap());
    let (mut tx, mut rx) = tokio::io::duplex(64);
    tx.write_u32(10).await.unwrap();
    tx.write_all(b"{").await.unwrap();
    drop(tx);
    assert!(
        wire::read::<_, Frame>(&mut rx, &Budget::new(64))
            .await
            .is_err()
    );
}
#[tokio::test]
async fn pump_preserves_partial_inbound_frame_while_sending_keepalives() {
    let (transport, mut remote) = tokio::io::duplex(32 * 1024);
    let (_, _, _, _, mb) = identities();
    let (commands, mut receive) = broker::commands(4);
    let (_sender, outgoing) = wire::queue(Budget::new(MAX_FRAME));
    let task = tokio::spawn(peer::pump(
        transport,
        mb.device_id,
        0,
        _sender.session(),
        commands,
        Budget::new(MAX_FRAME),
        outgoing,
    ));
    let bytes = wire::encode(&Frame::Gap { app: app() }).unwrap();
    remote.write_u32(bytes.len() as u32).await.unwrap();
    remote.write_all(&bytes[..2]).await.unwrap();
    let _: Frame = wire::read(&mut remote, &Budget::new(MAX_FRAME))
        .await
        .unwrap()
        .value;
    remote.write_all(&bytes[2..]).await.unwrap();
    let Command::Remote { frame, .. } = receive.recv().await.unwrap() else {
        panic!()
    };
    assert!(matches!(frame.value, Frame::Gap { .. }));
    drop(remote);
    assert!(task.await.unwrap().is_err());
}

#[tokio::test]
async fn wake_seam_never_reinserts_or_echoes_and_commit_dispatches_only_hint() {
    let (replay, mut broker) = new_broker().await;
    let store = broker.apps[&app()].store.clone();
    let changes = store.changes("events");
    let mut publications = store.publications();
    let (_, _, _, _, mb) = identities();
    let (sender, mut outgoing) = wire::queue(Budget::new(MAX_FRAME));
    broker.peers.lock().insert(mb.device_id, sender);
    let Reply::Subscription(mut notifications) = broker
        .local(Request::Subscribe { app: app() })
        .await
        .unwrap()
    else {
        panic!()
    };
    broker
        .remote(
            &remote_id(),
            Frame::Publication {
                app: app(),
                publication: ChannelPublication::Wake {
                    channel: "events".into(),
                },
            },
        )
        .await
        .unwrap();
    assert!(changes.has_changed().unwrap());
    let notification = notifications.recv().await.unwrap();
    assert!(matches!(
        serde_json::from_slice::<Notice>(&notification.bytes).unwrap(),
        Notice::Notification {
            notification: Notification::Wake { .. }
        }
    ));
    broker
        .remote(
            &remote_id(),
            Frame::Publication {
                app: app(),
                publication: ChannelPublication::Event(ChannelEvent {
                    id: ChannelEventId {
                        origin: "remote".into(),
                        sequence: 1,
                    },
                    channel: "events".into(),
                    payload: payload(1),
                    ephemeral: false,
                }),
            },
        )
        .await
        .unwrap();
    assert!(rows(&store).await.is_empty());
    assert!(publications.try_recv().is_err());
    assert!(notifications.try_recv().is_err());
    assert!(outgoing.try_recv().is_err());
    let committed = ChannelMessage {
        id: "10".into(),
        event_id: None,
        channel: "events".into(),
        r#type: "update".into(),
        data: serde_json::json!(42),
    };
    broker
        .committed(
            &app(),
            &committed,
            false,
            Some(ChannelPublication::Wake {
                channel: "events".into(),
            }),
        )
        .await
        .unwrap();
    let packet = outgoing.recv().await.unwrap();
    assert!(matches!(
        serde_json::from_slice::<Frame>(&packet.bytes).unwrap(),
        Frame::Publication {
            publication: ChannelPublication::Wake { .. },
            ..
        }
    ));
    let ChannelTarget::Hosted { token } = replay.target() else {
        unreachable!()
    };
    assert!(!String::from_utf8_lossy(&packet.bytes).contains(token.as_str()));
    assert!(rows(&store).await.is_empty());
}

#[tokio::test]
async fn transport_frame_overflow_is_gap_after_successful_commit() {
    let (_replay, mut broker) = new_broker().await;
    let before = publish(&mut broker, 1).await;
    let store = broker.apps[&app()].store.clone();
    let resets = store.resets("events");
    let reply = broker
        .local(Request::Publish {
            app: app(),
            channel: "events".into(),
            payload: ChannelPublishPayload {
                r#type: "update".into(),
                data: serde_json::json!("x".repeat(MAX_FRAME)),
            },
            ephemeral: false,
            lifecycle: None,
        })
        .await
        .unwrap();
    assert!(matches!(reply, Reply::Response(Response::Published { .. })));
    assert!(resets.has_changed().unwrap());
    current(&store, &before).await;
    assert_eq!(rows(&store).await.len(), 2);
}

#[test]
fn sync_auth_lifecycle_serializes_without_loss_and_rejects_path_traversal() {
    for ephemeral in [false, true] {
        let auth: tako_channels::ChannelAuthResponse = serde_json::from_value(
            serde_json::json!({"ok":true, "ephemeral":ephemeral, "keepaliveIntervalMs":123}),
        )
        .unwrap();
        let bytes = wire::encode(&Request::SyncChannel {
            app: app(),
            channel: "events".into(),
            auth: auth.clone(),
        })
        .unwrap();
        let Request::SyncChannel {
            auth: roundtrip, ..
        } = serde_json::from_slice(&bytes).unwrap()
        else {
            panic!()
        };
        assert_eq!(auth, roundtrip);
    }
    for scope in [
        "../production",
        "chat/../../etc",
        "chat/production/more",
        "/tmp/db",
    ] {
        assert!(scope.parse::<ProjectEnv>().is_err());
    }
}

#[tokio::test]
async fn expired_handshake_cannot_attach_a_ghost_peer() {
    let (_temp, mut broker) = new_broker().await;
    let (_, _, _, _, member) = identities();
    let (sender, receiver) = wire::queue(Budget::new(MAX_FRAME));
    drop(receiver);
    let (reply, answer) = oneshot::channel();
    broker
        .handle(Command::Attach {
            peer: member.device_id.clone(),
            generation: 0,
            sender,
            reply,
        })
        .await
        .unwrap();
    assert!(!answer.await.unwrap());
    let (sender, _receiver) = wire::queue(Budget::new(MAX_FRAME));
    let (reply, answer) = oneshot::channel();
    drop(answer);
    broker
        .handle(Command::Attach {
            peer: member.device_id,
            generation: 0,
            sender,
            reply,
        })
        .await
        .unwrap();
    assert!(broker.peers.lock().is_empty());
}

#[tokio::test]
async fn rejects_reverse_canonical_connection_direction() {
    let (net, a, b, ma, mb) = identities();
    let ra = BTreeMap::from([(mb.device_id.clone(), mb.clone())]);
    let rb = BTreeMap::from([(ma.device_id.clone(), ma.clone())]);
    let (mut x, mut y) = tokio::io::duplex(32 * 1024);
    let (left, right) = tokio::join!(
        peer::authenticate(
            &mut x,
            &net,
            &ma.device_id,
            &a,
            &ra,
            net.address(&mb.request.wg_public_key).into(),
            None
        ),
        peer::authenticate(
            &mut y,
            &net,
            &mb.device_id,
            &b,
            &rb,
            net.address(&ma.request.wg_public_key).into(),
            Some(&ma.device_id)
        ),
    );
    assert!(left.is_err());
    assert!(right.is_err());
}

#[tokio::test]
async fn peer_loss_control_fences_live_delivery_without_membership_change() {
    let (_temp, mut broker) = new_broker().await;
    let before = publish(&mut broker, 1).await;
    let store = broker.apps[&app()].store.clone();
    let mut resets = store.resets("events");
    let (_, _, _, _, mb) = identities();
    let (sender, _outgoing) = wire::queue(Budget::new(MAX_FRAME));
    broker.peers.lock().insert(mb.device_id.clone(), sender);
    let (_commands, receiver) = broker::commands(16);
    let (control, control_rx) = watch::channel(broker::Control::default());
    let (shutdown, shutdown_rx) = watch::channel(false);
    let actor = tokio::spawn(broker::run(broker, receiver, control_rx, shutdown_rx));
    control.send_replace(broker::Control {
        generation: 0,
        losses: BTreeMap::from([(mb.device_id, 1)]),
    });
    tokio::time::timeout(Duration::from_secs(3), resets.changed())
        .await
        .unwrap()
        .unwrap();
    current(&store, &before).await;
    shutdown.send_replace(true);
    actor.await.unwrap().unwrap();
}

#[tokio::test]
async fn local_subscribers_receive_internal_gap_after_mesh_queue_loss() {
    let (_temp, mut broker) = new_broker().await;
    let Reply::Subscription(mut notices) = broker
        .local(Request::Subscribe { app: app() })
        .await
        .unwrap()
    else {
        panic!()
    };
    let (_, _, _, _, mb) = identities();
    let (sender, _blocked_receiver) = wire::queue(Budget::new(1));
    broker.peers.lock().insert(mb.device_id, sender);
    let message = publish(&mut broker, 7).await;
    let committed = notices.recv().await.unwrap();
    assert!(
        matches!(serde_json::from_slice::<Notice>(&committed.bytes).unwrap(), Notice::Notification { notification: Notification::Committed { message: m, .. } } if m == message)
    );
    let gap = notices.recv().await.unwrap();
    assert!(matches!(
        serde_json::from_slice::<Notice>(&gap.bytes).unwrap(),
        Notice::Notification {
            notification: Notification::Gap
        }
    ));
    assert!(notices.try_recv().is_err());
}

#[tokio::test]
async fn stale_socket_cleanup_refuses_regular_files_and_symlink_locks() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let temp = tempfile::tempdir().unwrap();
    let socket = temp.path().join("channels.sock");
    std::fs::write(&socket, b"not a socket").unwrap();
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert!(ipc::bind(temp.path()).await.is_err());
    assert_eq!(std::fs::read(&socket).unwrap(), b"not a socket");
    std::fs::remove_file(temp.path().join("channels.lock")).unwrap();
    symlink(&socket, temp.path().join("channels.lock")).unwrap();
    assert!(ipc::bind(temp.path()).await.is_err());
    assert_eq!(std::fs::read(&socket).unwrap(), b"not a socket");
}

fn presence_member() -> tako_channels::PresenceMember {
    tako_channels::PresenceMember {
        connection_id: "ab".repeat(16),
        subject: Some("verified-user".into()),
        data: serde_json::json!({"typing":true}),
    }
}
async fn presence_members(broker: &mut Broker) -> Vec<tako_channels::PresenceMember> {
    let Reply::Response(Response::Presence { members }) = broker
        .local(Request::Presence {
            app: app(),
            channel: "room".into(),
        })
        .await
        .unwrap()
    else {
        panic!("presence rejected")
    };
    members
}
#[tokio::test]
async fn presence_updates_and_leaves_cross_peers_once_with_origin_bound_identity() {
    let (replay, mut left) = new_broker().await;
    let mut right = broker_for(&replay, remote_id(), Budget::new(MAX_FRAME)).await;
    let (send, mut frames) = wire::queue(Budget::new(MAX_FRAME));
    left.peers.lock().insert(remote_id(), send);
    let (send, mut echoes) = wire::queue(Budget::new(MAX_FRAME));
    right.peers.lock().insert(local_id(), send);
    let member = presence_member();
    let Reply::Response(Response::Ok) = left
        .local(Request::UpdatePresence {
            app: app(),
            channel: "room".into(),
            member: member.clone(),
        })
        .await
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(presence_members(&mut left).await, vec![member.clone()]);
    let frame: Frame = serde_json::from_slice(&frames.recv().await.unwrap().bytes).unwrap();
    right.remote(&local_id(), frame.clone()).await.unwrap();
    right.remote(&local_id(), frame).await.unwrap();
    let rows = presence_members(&mut right).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].connection_id,
        format!("{}:{}", local_id(), member.connection_id)
    );
    let probe: Frame = serde_json::from_slice(&echoes.try_recv().unwrap().bytes).unwrap();
    assert!(matches!(
        probe,
        Frame::Presence {
            publication: super::presence::Publication::Sync,
            ..
        }
    ));
    assert!(echoes.try_recv().is_err());
    let probe: Frame = serde_json::from_slice(&frames.try_recv().unwrap().bytes).unwrap();
    assert!(matches!(
        probe,
        Frame::Presence {
            publication: super::presence::Publication::Sync,
            ..
        }
    ));
    assert!(
        left.apps[&app()]
            .store
            .presence("room", 0)
            .unwrap()
            .is_empty()
    );
    assert!(
        right.apps[&app()]
            .store
            .presence("room", 0)
            .unwrap()
            .is_empty()
    );
    left.local(Request::RemovePresence {
        app: app(),
        channel: "room".into(),
        connection_id: member.connection_id,
    })
    .await
    .unwrap();
    let frame: Frame = serde_json::from_slice(&frames.recv().await.unwrap().bytes).unwrap();
    right.remote(&local_id(), frame).await.unwrap();
    assert!(presence_members(&mut left).await.is_empty());
    assert!(presence_members(&mut right).await.is_empty());
}
#[tokio::test]
async fn presence_rejects_foreign_identity_and_drops_peer_leases_on_gap() {
    let (_temp, mut broker) = new_broker().await;
    broker
        .local(Request::UpdatePresence {
            app: app(),
            channel: "room".into(),
            member: presence_member(),
        })
        .await
        .unwrap();
    let peer = remote_id();
    let member = super::presence::local_member(&peer, "room", &presence_member()).unwrap();
    let expires_at_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
        + 45_000;
    let frame = Frame::Presence {
        app: app(),
        publication: super::presence::Publication::Update {
            channel: "room".into(),
            member,
            expires_at_ms,
            sequence: 1,
        },
    };
    assert!(broker.remote(&local_id(), frame.clone()).await.is_err());
    broker.remote(&peer, frame).await.unwrap();
    assert_eq!(presence_members(&mut broker).await.len(), 2);
    broker.fence().await.unwrap();
    assert_eq!(presence_members(&mut broker).await, vec![presence_member()]);
}
#[tokio::test]
async fn presence_ipc_roundtrips_over_real_duplex() {
    let (_temp, broker) = new_broker().await;
    let (commands, receiver) = broker::commands(8);
    let (_control, control_rx) = watch::channel(broker::Control::default());
    let (shutdown, shutdown_rx) = watch::channel(false);
    let actor = tokio::spawn(broker::run(broker, receiver, control_rx, shutdown_rx));
    for request in [
        Request::UpdatePresence {
            app: app(),
            channel: "room".into(),
            member: presence_member(),
        },
        Request::Presence {
            app: app(),
            channel: "room".into(),
        },
    ] {
        let (mut client, server) = tokio::io::duplex(8192);
        let task = tokio::spawn(ipc::serve(
            server,
            commands.clone(),
            Budget::new(MAX_FRAME),
            Budget::new(8 * MAX_FRAME),
        ));
        let querying = matches!(request, Request::Presence { .. });
        wire::write(&mut client, &request).await.unwrap();
        let response: Response = wire::read(&mut client, &Budget::new(MAX_FRAME))
            .await
            .unwrap()
            .value;
        if querying {
            assert!(
                matches!(response, Response::Presence { members } if members == vec![presence_member()])
            );
        } else {
            assert!(matches!(response, Response::Ok));
        }
        task.await.unwrap().unwrap();
    }
    shutdown.send_replace(true);
    actor.await.unwrap().unwrap();
}

#[tokio::test]
async fn first_presence_query_discovers_existing_peer_leases_without_client_renewal() {
    let (replay, mut left) = new_broker().await;
    left.local(Request::UpdatePresence {
        app: app(),
        channel: "room".into(),
        member: presence_member(),
    })
    .await
    .unwrap();
    let mut right = broker_for(&replay, remote_id(), Budget::new(MAX_FRAME)).await;
    let (left_sender, mut left_out) = wire::queue(Budget::new(MAX_FRAME));
    let (right_sender, mut right_out) = wire::queue(Budget::new(MAX_FRAME));
    left.peers.lock().insert(remote_id(), left_sender);
    right.peers.lock().insert(local_id(), right_sender);
    assert!(presence_members(&mut right).await.is_empty());
    let query: Frame = serde_json::from_slice(&right_out.recv().await.unwrap().bytes).unwrap();
    left.remote(&remote_id(), query).await.unwrap();
    let snapshot: Frame = serde_json::from_slice(&left_out.recv().await.unwrap().bytes).unwrap();
    right.remote(&local_id(), snapshot).await.unwrap();
    assert_eq!(presence_members(&mut right).await.len(), 1);
    assert!(right_out.try_recv().is_err());
}

#[tokio::test]
async fn disconnected_or_expired_ipc_cannot_commit_queued_mutations() {
    let (_temp, mut broker) = new_broker().await;
    let store = broker.apps[&app()].store.clone();
    for expired in [false, true] {
        let (mut client, server) = tokio::io::duplex(8192);
        let (commands, mut receiver) = broker::commands(1);
        let budget = Budget::new(MAX_FRAME);
        let replies = Budget::new(MAX_FRAME);
        let task = tokio::spawn(ipc::serve(
            server,
            commands,
            budget.clone(),
            replies.clone(),
        ));
        wire::write(
            &mut client,
            &Request::Publish {
                app: app(),
                channel: "events".into(),
                payload: payload(1),
                ephemeral: false,
                lifecycle: None,
            },
        )
        .await
        .unwrap();
        let mut command = receiver.recv().await.unwrap();
        if expired {
            let Command::Local { deadline, .. } = &mut command else {
                panic!("local")
            };
            *deadline = tokio::time::Instant::now();
        } else {
            drop(client);
            assert!(task.await.unwrap().is_err());
            broker.handle(command).await.unwrap();
            assert!(budget.take(MAX_FRAME).is_ok());
            assert!(replies.take(MAX_FRAME).is_ok());
            continue;
        }
        broker.handle(command).await.unwrap();
        assert!(task.await.unwrap().is_err());
        assert!(budget.take(MAX_FRAME).is_ok());
        assert!(replies.take(MAX_FRAME).is_ok());
    }
    assert!(rows(&store).await.is_empty());
}

#[tokio::test]
async fn ipc_reply_budget_survives_blocked_write_and_releases_on_disconnect() {
    let (mut client, server) = tokio::io::duplex(256);
    let (commands, mut receiver) = broker::commands(2);
    let replies = Budget::new(MAX_FRAME);
    let task = tokio::spawn(ipc::serve(
        server,
        commands.clone(),
        Budget::new(MAX_FRAME),
        replies.clone(),
    ));
    wire::write(
        &mut client,
        &Request::Presence {
            app: app(),
            channel: "events".into(),
        },
    )
    .await
    .unwrap();
    let Command::Local {
        reply, admission, ..
    } = receiver.recv().await.unwrap()
    else {
        panic!("local")
    };
    let mut member = presence_member();
    member.data = serde_json::json!("x".repeat(8192));
    assert!(
        reply
            .send((
                Reply::Response(Response::Presence {
                    members: vec![member]
                }),
                admission
            ))
            .is_ok()
    );
    // The response is larger than the duplex capacity. Its reservation remains owned by IPC.
    assert!(replies.take(1).is_err());
    let (mut second, server) = tokio::io::duplex(256);
    let second_task = tokio::spawn(ipc::serve(
        server,
        commands,
        Budget::new(MAX_FRAME),
        replies.clone(),
    ));
    wire::write(
        &mut second,
        &Request::Presence {
            app: app(),
            channel: "events".into(),
        },
    )
    .await
    .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(20), receiver.recv())
            .await
            .is_err()
    );
    drop(client);
    assert!(task.await.unwrap().is_err());
    let next = tokio::time::timeout(Duration::from_secs(1), receiver.recv())
        .await
        .unwrap()
        .unwrap();
    drop(second);
    assert!(second_task.await.unwrap().is_err());
    drop(next);
    assert!(replies.take(MAX_FRAME).is_ok());
}

#[tokio::test]
async fn backend_registration_change_rejects_without_replacing_writer_and_same_config_recovers() {
    let (replay, mut broker) = new_broker().await;
    let old = broker.apps[&app()].store.clone();
    let first = publish(&mut broker, 1).await;
    // A binding the database does not know cannot open the app's history.
    assert!(matches!(
        broker
            .local(Request::Register {
                app: app(),
                target: target_at(&replay.server.url),
            })
            .await
            .unwrap(),
        Reply::Response(Response::Rejected)
    ));
    assert!(Arc::ptr_eq(&old, &broker.apps[&app()].store));
    assert!(matches!(
        broker
            .local(Request::Register {
                app: app(),
                target: replay.target()
            })
            .await
            .unwrap(),
        Reply::Response(Response::Ok)
    ));
    publish(&mut broker, 2).await;
    assert_eq!(
        old.read_after_async("events", Some(first.id.parse().unwrap()), 10)
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn unauthenticated_peer_failure_cannot_attach_or_request_replay_fence() {
    let (net, a, _b, ma, mb) = identities();
    let rogue = LocalDeviceKeys::generate().unwrap();
    let roster = BTreeMap::from([(mb.device_id.clone(), mb.clone())]);
    let remote_roster = BTreeMap::from([(ma.device_id.clone(), ma.clone())]);
    let (server, mut remote) = tokio::io::duplex(8192);
    let (commands, mut receiver) = broker::commands(1);
    let (end, _) = tokio::join!(
        peer::serve_stream(
            server,
            &net,
            &ma.device_id,
            &a,
            &roster,
            IpAddr::V6(net.address(&mb.request.wg_public_key)),
            Some(&mb.device_id),
            0,
            commands,
            Budget::new(MAX_FRAME),
            Budget::new(MAX_FRAME)
        ),
        peer::authenticate(
            &mut remote,
            &net,
            &mb.device_id,
            &rogue,
            &remote_roster,
            IpAddr::V6(net.address(&ma.request.wg_public_key)),
            None
        ),
    );
    assert!(!end.authenticated);
    assert!(end.result.is_err());
    assert!(receiver.try_recv().is_err());
}

#[tokio::test]
async fn authenticated_peer_loss_requests_fence_even_when_admission_fails() {
    let (net, a, b, ma, mb) = identities();
    let roster = BTreeMap::from([(mb.device_id.clone(), mb.clone())]);
    let remote_roster = BTreeMap::from([(ma.device_id.clone(), ma.clone())]);
    let (server, mut remote) = tokio::io::duplex(8192);
    let (commands, receiver) = broker::commands(1);
    drop(receiver);
    let (end, authenticated) = tokio::join!(
        peer::serve_stream(
            server,
            &net,
            &ma.device_id,
            &a,
            &roster,
            IpAddr::V6(net.address(&mb.request.wg_public_key)),
            Some(&mb.device_id),
            0,
            commands,
            Budget::new(MAX_FRAME),
            Budget::new(MAX_FRAME)
        ),
        peer::authenticate(
            &mut remote,
            &net,
            &mb.device_id,
            &b,
            &remote_roster,
            IpAddr::V6(net.address(&ma.request.wg_public_key)),
            None
        ),
    );
    assert!(authenticated.is_ok());
    assert!(end.authenticated);
    assert!(end.result.is_err());
}

#[tokio::test]
async fn re_registration_with_a_changed_backend_replaces_the_store_and_retires_old_subscriptions() {
    let (replay, mut broker) = new_broker().await;
    let before = publish(&mut broker, 1).await;
    let previous = broker.apps[&app()].store.clone();
    let Reply::Subscription(mut notices) = broker
        .local(Request::Subscribe { app: app() })
        .await
        .unwrap()
    else {
        panic!()
    };
    // As if the broker had registered the app before its credential rotated.
    broker.apps.get_mut(&app()).unwrap().target = target_at(&replay.server.url);
    assert!(matches!(
        broker
            .local(Request::Register {
                app: app(),
                target: replay.target()
            })
            .await
            .unwrap(),
        Reply::Response(Response::Ok)
    ));
    let application = &broker.apps[&app()];
    assert!(!Arc::ptr_eq(&previous, &application.store));
    assert!(application.target == replay.target());
    assert!(application.subscribers.lock().is_empty());
    let packet = notices.recv().await.unwrap();
    assert!(matches!(
        serde_json::from_slice::<Notice>(&packet.bytes).unwrap(),
        Notice::Notification {
            notification: Notification::BackendChanged
        }
    ));
    // The rotated binding names the same history.
    current(&broker.apps[&app()].store, &before).await;
    let after = publish(&mut broker, 2).await;
    let rows = rows(&broker.apps[&app()].store).await;
    assert_eq!(rows.last().map(|row| row.id.clone()), Some(after.id));
}

#[tokio::test]
async fn unresponsive_backend_registration_ends_at_the_deadline_without_stalling_other_apps() {
    let (replay, mut broker) = new_broker().await;
    // A database endpoint that accepts the connection and then never answers,
    // released shortly after the broker's deadline so the worker exits.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        tokio::time::sleep(Duration::from_millis(1500)).await;
        drop(socket);
    });
    let stalled: ProjectEnv = "stalled/production".parse().unwrap();
    let started = tokio::time::Instant::now();
    let reply = broker
        .local_until(
            Request::Register {
                app: stalled.clone(),
                target: target_at(&format!("http://127.0.0.1:{port}")),
            },
            started + Duration::from_millis(300),
        )
        .await
        .unwrap();
    assert!(matches!(reply, Reply::Response(Response::Rejected)));
    assert!(started.elapsed() < Duration::from_secs(1));
    assert!(!broker.apps.contains_key(&stalled));
    // Other applications keep registering and publishing meanwhile.
    let other: ProjectEnv = "other/production".parse().unwrap();
    assert!(matches!(
        tokio::time::timeout(
            Duration::from_secs(2),
            broker.local(Request::Register {
                app: other.clone(),
                target: replay.target()
            })
        )
        .await
        .unwrap()
        .unwrap(),
        Reply::Response(Response::Ok)
    ));
    publish(&mut broker, 1).await;
    server.await.unwrap();
}

#[tokio::test]
async fn lifecycle_publish_never_downgrades_after_dropped_connections() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("channels.sock");
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    let server = tokio::spawn(async move {
        for attempt in 0..3 {
            let (mut stream, _) = listener.accept().await.unwrap();
            let request: Request = wire::read(&mut stream, &Budget::new(MAX_FRAME))
                .await
                .unwrap()
                .value;
            let Request::Publish {
                channel,
                payload,
                lifecycle: Some(lifecycle),
                ..
            } = request
            else {
                panic!("every attempt must send the lifecycle atomically with the publish");
            };
            assert_eq!(lifecycle.replay_window_ms, 86_400_000);
            if attempt == 2 {
                wire::write(
                    &mut stream,
                    &Response::Published {
                        message: tako_channels::ChannelMessage {
                            id: "1".into(),
                            event_id: None,
                            channel,
                            r#type: payload.r#type,
                            data: payload.data,
                        },
                    },
                )
                .await
                .unwrap();
            }
        }
    });
    let client = Client::new(path);
    for attempt in 0..3 {
        let lifecycle =
            serde_json::from_value(serde_json::json!({"replayWindowMs": 86_400_000})).unwrap();
        let result = client
            .publish(
                app(),
                "events".into(),
                payload(attempt),
                false,
                Some(lifecycle),
            )
            .await;
        assert_eq!(result.is_ok(), attempt == 2);
    }
    server.await.unwrap();
}
