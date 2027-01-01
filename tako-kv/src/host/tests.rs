use super::*;

fn host() -> (tempfile::TempDir, KvHost) {
    let dir = tempfile::tempdir().unwrap();
    let host = KvHost::new(HostConfig::default());
    (dir, host)
}

fn get(key: &str) -> KvRequest {
    KvRequest::Get { key: key.into() }
}

fn put(key: &str, json: &str) -> KvRequest {
    KvRequest::Put {
        key: key.into(),
        json: json.into(),
        ttl_ms: None,
    }
}

#[test]
fn apps_reach_their_own_bindings_only() {
    let (dir, host) = host();
    let sessions = StoreId::parse("sessions").unwrap();
    host.register(sessions.clone(), dir.path().join("sessions"))
        .unwrap();
    host.set_bindings(
        "shop/production",
        vec![Binding {
            token_hash: hash_token("token"),
            store: sessions.clone(),
            home: Home::Local,
        }],
    );
    // A release command's temporary scope belongs to the same environment.
    host.set_bindings(
        "shop/production#release",
        vec![Binding {
            token_hash: hash_token("release-token"),
            store: sessions.clone(),
            home: Home::Local,
        }],
    );
    assert_eq!(
        host.call("shop/production", "token", put("k", r#"{"a":1}"#))
            .unwrap(),
        serde_json::Value::Null
    );
    assert_eq!(
        host.call("shop/production", "release-token", get("k"))
            .unwrap(),
        serde_json::json!(r#"{"a":1}"#)
    );
    // Another app cannot use a token it learned, and unknown tokens fail.
    for (app, token) in [("other/production", "token"), ("shop/production", "nope")] {
        let error = host.call(app, token, get("k")).unwrap_err();
        assert_eq!(error.code, Some(ErrorCode::Unavailable));
    }
    // Invalid requests are refused before anything runs.
    let error = host
        .call("shop/production", "token", put("k", "not json"))
        .unwrap_err();
    assert_eq!(error.code, Some(ErrorCode::InvalidRequest));
    let error = host
        .call("shop/production", "token", get(&"k".repeat(1025)))
        .unwrap_err();
    assert_eq!(error.code, Some(ErrorCode::InvalidRequest));
    // Revoking the binding ends access.
    host.set_bindings("shop/production", Vec::new());
    assert!(host.call("shop/production", "token", get("k")).is_err());
    assert_eq!(
        host.admin(&sessions, get("k")).unwrap(),
        serde_json::json!(r#"{"a":1}"#)
    );
}

#[test]
fn overlapping_hosts_observe_commits_deletes_and_restores() {
    let (dir, old) = host();
    let next = KvHost::new(HostConfig::default());
    let id = StoreId::parse("sessions").unwrap();
    let path = dir.path().join("sessions");
    old.register(id.clone(), path.clone()).unwrap();
    next.register(id.clone(), path).unwrap();
    let key = "session:a/b%2F../日本語";
    old.admin(&id, put(key, "null")).unwrap();
    assert_eq!(
        next.admin(&id, get(key)).unwrap(),
        serde_json::json!("null")
    );

    let snapshot = dir.path().join("snapshot.redb");
    next.export(&id, &snapshot).unwrap();
    next.admin(&id, KvRequest::Delete { key: key.into() })
        .unwrap();
    assert_eq!(old.admin(&id, get(key)).unwrap(), serde_json::Value::Null);
    old.import(&id, &snapshot).unwrap();
    assert_eq!(
        next.admin(&id, get(key)).unwrap(),
        serde_json::json!("null")
    );
    old.close_all();
    next.admin(&id, put(key, "42")).unwrap();
    assert_eq!(next.admin(&id, get(key)).unwrap(), serde_json::json!("42"));
}

#[test]
fn closed_stores_are_unavailable() {
    let dir = tempfile::tempdir().unwrap();
    let host = KvHost::new(HostConfig::default());
    let id = StoreId::parse("small").unwrap();
    host.register(id.clone(), dir.path().join("small")).unwrap();
    host.admin(&id, put("k", "1")).unwrap();
    host.close_all();
    let error = host.admin(&id, get("k")).unwrap_err();
    assert_eq!(error.code, Some(ErrorCode::Unavailable));
}

#[tokio::test(flavor = "multi_thread")]
async fn other_servers_forward_with_their_grant() {
    let (dir, home) = host();
    let id = StoreId::parse("sessions").unwrap();
    home.register(id.clone(), dir.path().join("sessions"))
        .unwrap();
    home.set_remote_grants("shop/production", BTreeSet::from([id.clone()]), "grant-key");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = listener.local_addr().unwrap();
    tokio::spawn(crate::serve_peers(
        home.clone(),
        listener,
        Arc::new(|ip: std::net::IpAddr| ip.is_loopback()),
    ));

    let edge = KvHost::new(HostConfig::default());
    let bind = |key: &str| {
        vec![Binding {
            token_hash: hash_token("edge-token"),
            store: id.clone(),
            home: Home::Remote {
                upstream,
                key: key.into(),
            },
        }]
    };
    edge.set_bindings("shop/production#release", bind("grant-key"));
    let call = {
        let edge = edge.clone();
        move |request: KvRequest| {
            let edge = edge.clone();
            async move {
                tokio::task::spawn_blocking(move || {
                    edge.call("shop/production", "edge-token", request)
                })
                .await
                .unwrap()
            }
        }
    };
    call(put("challenge", r#""xyz""#)).await.unwrap();
    assert_eq!(
        call(get("challenge")).await.unwrap(),
        serde_json::json!(r#""xyz""#)
    );
    // Reused connections keep working, and the data lives on the home server.
    for _ in 0..20 {
        call(get("challenge")).await.unwrap();
    }
    assert_eq!(
        home.admin(&id, get("challenge")).unwrap(),
        serde_json::json!(r#""xyz""#)
    );
    call(KvRequest::Delete {
        key: "challenge".into(),
    })
    .await
    .unwrap();
    assert_eq!(
        call(get("challenge")).await.unwrap(),
        serde_json::Value::Null
    );

    // A wrong grant key, or a store outside the grant, is refused.
    edge.set_bindings("shop/production#release", bind("wrong"));
    let error = call(get("challenge")).await.unwrap_err();
    assert_eq!(error.message, REFUSED);
    assert_eq!(error.code, Some(ErrorCode::Unavailable));
    // A server that cannot be reached reports so.
    let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gone = closed.local_addr().unwrap();
    drop(closed);
    edge.set_bindings(
        "shop/production",
        vec![Binding {
            token_hash: hash_token("edge-token"),
            store: id.clone(),
            home: Home::Remote {
                upstream: gone,
                key: "grant-key".into(),
            },
        }],
    );
    let error = call(get("challenge")).await.unwrap_err();
    assert_eq!(error.code, Some(ErrorCode::Unavailable));
    assert!(error.message.contains("not reachable"), "{}", error.message);
}

#[test]
fn failed_registration_can_be_retried() {
    let (dir, host) = host();
    let id = StoreId::parse("retry").unwrap();
    let path = dir.path().join("retry");
    std::fs::write(&path, b"wrong type").unwrap();
    assert!(host.register(id.clone(), path.clone()).is_err());
    std::fs::remove_file(&path).unwrap();
    host.register(id.clone(), path).unwrap();
    assert!(host.size_bytes(&id).unwrap() > 0);
}

#[tokio::test]
async fn second_process_commits_and_exits_while_first_host_is_open() {
    const CHILD_PATH: &str = "TAKO_TEST_KV_HANDOFF";
    let id = StoreId::parse("sessions").unwrap();
    if let Some(path) = std::env::var_os(CHILD_PATH) {
        let host = KvHost::new(HostConfig::default());
        host.register(id.clone(), path.into()).unwrap();
        assert_eq!(host.admin(&id, get("k")).unwrap(), serde_json::json!("1"));
        host.admin(&id, put("k", "2")).unwrap();
        // Simulate an exit without running destructors after the acknowledgment.
        std::process::exit(0);
    }
    let (dir, host) = host();
    let path = dir.path().join("sessions");
    host.register(id.clone(), path.clone()).unwrap();
    host.admin(&id, put("k", "1")).unwrap();
    host.checkpoint(&id, &dir.path().join("export")).unwrap()();
    let result = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "host::tests::second_process_commits_and_exits_while_first_host_is_open",
        ])
        .env(CHILD_PATH, path)
        .status()
        .unwrap();
    assert!(result.success());
    assert!(host.has_changes(&id));
    assert_eq!(host.admin(&id, get("k")).unwrap(), serde_json::json!("2"));
}

#[tokio::test]
async fn native_backup_and_restore_preserve_ownership_and_revision_tracking() {
    let (dir, host) = host();
    let id = StoreId::parse("sessions").unwrap();
    let root = dir.path().join("sessions");
    let key = [0x57; 32];
    KvHost::create_with_key(&root, key).unwrap();
    assert!(KvHost::create_with_key(&root, [1; 32]).is_err());
    host.register(id.clone(), root.clone()).unwrap();
    let other = KvHost::new(HostConfig::default());
    other.register(id.clone(), root.clone()).unwrap();
    let archive = dir.path().join("checkpoint");
    host.admin(&id, put("k", "1")).unwrap();
    let confirm = host.checkpoint(&id, &archive).unwrap();
    assert!(host.has_changes(&id));
    other.admin(&id, put("k", "2")).unwrap();
    confirm();
    assert!(host.has_changes(&id));
    host.import(&id, &archive).unwrap();
    assert_eq!(other.admin(&id, get("k")).unwrap(), serde_json::json!("1"));
    host.checkpoint(&id, &dir.path().join("second")).unwrap()();
    assert!(!host.has_changes(&id));
    host.close_all();
    other.close_all();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires nats-server"]
async fn network_namespace_grants_ttl_and_recovery() {
    let (dir, host) = host();
    let network = tako_broker::Brokers::default();
    let ip = "127.73.2.1".parse().unwrap();
    network
        .start(
            dir.path().join("broker"),
            "kv".into(),
            1,
            ip,
            true,
            Arc::new(move || tako_broker::PeerMap::from([(1, ip)]).into()),
        )
        .unwrap();
    network.primary().ensure().await.unwrap();
    host.attach_broker(network.primary().bus.clone(), "host".into());
    let other = KvHost::new(HostConfig::default());
    other.attach_broker(network.primary().bus.clone(), "second".into());
    let id = StoreId::parse("sessions").unwrap();
    host.create_namespace(&id, "A").unwrap();
    let root = dir.path().join("archive");
    KvHost::create_with_key(&root, [0x57; 32]).unwrap();
    host.register(id.clone(), root.clone()).unwrap();
    let key = "α : *** . >";
    host.admin(&id, put(key, "null")).unwrap();
    let scope = "shop/production";
    other.set_bindings(
        scope,
        vec![Binding {
            token_hash: hash_token("token"),
            store: id.clone(),
            home: Home::Broker {
                authority: "host".into(),
                key: "secret".into(),
            },
        }],
    );
    assert!(other.call(scope, "token", get(key)).is_err());
    host.publish_grants(scope, &["sessions".into()].into(), "secret")
        .unwrap();
    assert_eq!(other.call(scope, "token", get(key)).unwrap(), "null");
    assert!(other.call("shop/preview", "token", get(key)).is_err());
    host.admin(
        &id,
        KvRequest::Put {
            key: "temp".into(),
            json: "12".into(),
            ttl_ms: Some(60),
        },
    )
    .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(85)).await;
    assert_eq!(
        host.admin(&id, get("temp")).unwrap(),
        serde_json::Value::Null
    );
    let file = dir.path().join("export");
    assert_eq!(host.export(&id, &file).unwrap().keys, 1);
    other
        .call(scope, "token", KvRequest::Delete { key: key.into() })
        .unwrap();
    assert_eq!(host.admin(&id, get(key)).unwrap(), serde_json::Value::Null);
    host.import(&id, &file).unwrap();
    assert_eq!(other.call(scope, "token", get(key)).unwrap(), "null");
    let archive = dir.path().join("checkpoint");
    host.checkpoint(&id, &archive).unwrap()();
    assert!(!host.has_changes(&id));
    other.call(scope, "token", put(key, "123")).unwrap();
    assert!(host.has_changes(&id));
    host.import(&id, &archive).unwrap();
    assert_eq!(other.call(scope, "token", get(key)).unwrap(), "null");
    host.publish_grants(scope, &BTreeSet::new(), "").unwrap();
    assert!(other.call(scope, "token", get(key)).is_err());
    host.delete_namespace(&id).unwrap();
    assert!(host.admin(&id, get(key)).is_err());
    network.stop();
}

#[test]
#[ignore = "requires nats-server in PATH"]
fn cold_restore_publishes_only_a_valid_missing_namespace() {
    use tako_broker::testing::Cluster;
    let dir = tempfile::tempdir().unwrap();
    let archive = dir.path().join("backup");
    let id = StoreId::parse("sessions").unwrap();
    let generation = "a".repeat(32);
    let attach = |bus| {
        let host = KvHost::new(HostConfig::default());
        host.attach_broker(bus, "home".into());
        host.register(id.clone(), dir.path().join("store")).unwrap();
        host
    };
    {
        let mut original = Cluster::new(&dir.path().join("old"), 51, 1);
        original.start();
        let source = attach(original.connect(0));
        source.create_namespace(&id, &generation).unwrap();
        source.admin(&id, put("key", "42")).unwrap();
        source.checkpoint(&id, &archive).unwrap()();
    }
    let mut fresh = Cluster::new(&dir.path().join("new"), 52, 1);
    fresh.start();
    let host = attach(fresh.connect(0));
    assert!(host.primary_bucket(&id).is_err());
    assert!(host.import(&id, &archive).is_err());
    assert!(
        host.restore_missing_namespace(&id, "invalid", &archive)
            .is_err()
    );
    let broken = dir.path().join("broken");
    std::fs::write(&broken, "invalid archive").unwrap();
    assert!(
        host.restore_missing_namespace(&id, &generation, &broken)
            .is_err()
    );
    assert!(host.admin(&id, get("key")).is_err());
    let recover = || host.restore_missing_namespace(&id, &generation, &archive);
    assert_eq!(recover().unwrap().keys, 1);
    assert_eq!(host.admin(&id, get("key")).unwrap(), "42");
    host.admin(&id, put("key", "43")).unwrap();
    assert!(recover().is_err());
    assert_eq!(host.admin(&id, get("key")).unwrap(), "43");
    host.fence_namespace("home", &id, &generation).unwrap();
    assert!(recover().is_err());
    host.delete_namespace(&id).unwrap();
    assert!(recover().is_err());
}
