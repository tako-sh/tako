use super::*;
use crate::ChannelAuthResponse;
use futures_util::{SinkExt, StreamExt};
use pingora_core::protocols::l4::stream::Stream;
use pingora_proxy::Session;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_tungstenite::{connect_async, tungstenite::Message};

#[tokio::test]
async fn presence_websockets_isolate_chats_and_track_verified_tabs() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    // A missing replay socket cannot prevent a live-only handshake.
    let dir = tempfile::tempdir().unwrap();
    let store = std::sync::Arc::new(
        crate::ChannelStore::open_broker(
            dir.path().join("offline.sock"),
            "live/production".into(),
            false,
        )
        .unwrap(),
    );
    let server = tokio::spawn(async move {
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            let store = store.clone();
            tokio::spawn(async move {
                let mut session = Session::new_h1(Box::new(Stream::from(socket)));
                session.read_request().await.unwrap();
                let query = session.req_header().uri.query().unwrap_or_default();
                let schema = json!({"type":"object", "properties": {"chatId": {"type": "string"}}});
                let params = crate::params::validate_query(&schema, query).unwrap();
                let auth: ChannelAuthResponse = serde_json::from_value(json!({
                    "ok": true, "subject": "verified-user", "transport": "ws",
                }))
                .unwrap();
                let response = build_websocket_upgrade_response(session.req_header()).unwrap();
                session
                    .write_response_header(Box::new(response), false)
                    .await
                    .unwrap();
                let _ = serve(
                    &mut session,
                    &store,
                    &crate::ChannelStream::new("tako.presence:chat", &params),
                    crate::ReplayFrom::Head,
                    auth,
                    params,
                    Default::default(),
                )
                .await;
            });
        }
    });

    let (mut first, _) = connect_async(format!("ws://{addr}/?chatId=one"))
        .await
        .unwrap();
    assert!(
        first
            .next()
            .await
            .unwrap()
            .unwrap()
            .to_text()
            .unwrap()
            .contains("tako.presence.ready")
    );
    first
        .send(Message::text(
            r#"{"type":"tako.presence","subject":"forged","data":{"typing":false}}"#,
        ))
        .await
        .unwrap();
    let snapshot: Value =
        serde_json::from_str(first.next().await.unwrap().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(snapshot["members"].as_array().unwrap().len(), 1);
    assert_eq!(snapshot["members"][0]["subject"], "verified-user");
    let first_id = snapshot["connectionId"].clone();

    let (mut other_chat, _) = connect_async(format!("ws://{addr}/?chatId=two"))
        .await
        .unwrap();
    other_chat.next().await.unwrap().unwrap();
    other_chat
        .send(Message::text(r#"{"type":"tako.presence","data":{}}"#))
        .await
        .unwrap();
    let snapshot: Value =
        serde_json::from_str(other_chat.next().await.unwrap().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(snapshot["members"].as_array().unwrap().len(), 1);
    assert_ne!(snapshot["connectionId"], first_id);

    let (mut second, _) = connect_async(format!("ws://{addr}/?chatId=one"))
        .await
        .unwrap();
    second.next().await.unwrap().unwrap();
    second
        .send(Message::text(
            r#"{"type":"tako.presence","data":{"typing":true}}"#,
        ))
        .await
        .unwrap();
    let snapshot: Value =
        serde_json::from_str(second.next().await.unwrap().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(snapshot["members"].as_array().unwrap().len(), 2);
    let snapshot = tokio::time::timeout(std::time::Duration::from_secs(3), first.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let snapshot: Value = serde_json::from_str(snapshot.to_text().unwrap()).unwrap();
    assert_eq!(snapshot["members"].as_array().unwrap().len(), 2);
    second.close(None).await.unwrap();
    let snapshot = tokio::time::timeout(std::time::Duration::from_secs(3), first.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let snapshot: Value = serde_json::from_str(snapshot.to_text().unwrap()).unwrap();
    assert_eq!(snapshot["members"].as_array().unwrap().len(), 1);
    assert_eq!(snapshot["members"][0]["connectionId"], first_id);
    first.close(None).await.unwrap();
    other_chat.close(None).await.unwrap();
    server.abort();
}

#[tokio::test]
async fn ephemeral_websockets_publish_live_without_replaying_old_events() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let db = crate::test_db::TestDb::start();
    let store = db.open().await;
    let server_store = store.clone();
    let server = tokio::spawn(async move {
        for _ in 0..2 {
            let (socket, _) = listener.accept().await.unwrap();
            let store = server_store.clone();
            tokio::spawn(async move {
                let mut session = Session::new_h1(Box::new(Stream::from(socket)));
                session.read_request().await.unwrap();
                let auth =
                    serde_json::from_value(json!({"ok":true,"ephemeral":true,"transport":"ws"}))
                        .unwrap();
                let response = build_websocket_upgrade_response(session.req_header()).unwrap();
                session
                    .write_response_header(Box::new(response), false)
                    .await
                    .unwrap();
                let _ = serve(
                    &mut session,
                    &store,
                    &crate::ChannelStream::new("live", &json!({})),
                    crate::ReplayFrom::After(crate::ReplayCursor::unscoped(-100)),
                    auth,
                    json!({}),
                    Default::default(),
                )
                .await;
            });
        }
    });
    let old = store
        .publish_ephemeral(
            "live",
            &crate::ChannelPublishPayload {
                r#type: "old".into(),
                data: json!(0),
            },
        )
        .unwrap();
    for n in [1, 2] {
        let (mut client, _) = connect_async(format!("ws://{addr}/")).await.unwrap();
        client
            .send(Message::text(
                json!({"type":"progress","data":n}).to_string(),
            ))
            .await
            .unwrap();
        let message = tokio::time::timeout(std::time::Duration::from_secs(2), client.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(message.to_text().unwrap()).unwrap(),
            json!({"id":"","eventId":{"origin":old.event_id.as_ref().unwrap().origin,"sequence":n + 1},"channel":"live","type":"progress","data":n})
        );
        client.close(None).await.unwrap();
    }
    assert!(
        store
            .read_after_async("live", None, 100)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(db.query_i64("SELECT COUNT(*) FROM tako_replay_streams"), 0);
    server.abort();
}

#[tokio::test]
async fn ephemeral_duplex_websockets_preserve_identity_without_replaying_old_events() {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let db = crate::test_db::TestDb::start();
        let store = db.open().await;
        let old = store.publish_ephemeral("live", &crate::ChannelPublishPayload {
            r#type: "old".into(),
            data: 0.into(),
        }).unwrap();
        for n in [1, 2] {
            let (client, io) = tokio::io::duplex(16384);
            let server_store = store.clone();
            let server = tokio::spawn(async move {
                let mut session = Session::new_h1(Box::new(io));
                session.read_request().await.unwrap();
                let response = build_websocket_upgrade_response(session.req_header()).unwrap();
                session.write_response_header(Box::new(response), false).await.unwrap();
                serve(
                    &mut session,
                    &server_store,
                    &crate::ChannelStream::new("live", &json!({})),
                    crate::ReplayFrom::After(crate::ReplayCursor::unscoped(-100)),
                    serde_json::from_value(json!({"ok":true,"ephemeral":true,"transport":"ws"})).unwrap(),
                    json!({}),
                    Default::default(),
                ).await.unwrap();
            });
            let (mut client, response) = tokio_tungstenite::client_async("ws://local/", client).await.unwrap();
            assert_eq!(response.status(), 101);
            client.send(Message::text(json!({"type":"progress", "data":n}).to_string())).await.unwrap();
            let message = client.next().await.unwrap().unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(message.to_text().unwrap()).unwrap(),
                json!({"id":"", "eventId":{"origin":old.event_id.as_ref().unwrap().origin,"sequence":n + 1},
                    "channel":"live", "type":"progress", "data":n})
            );
            client.close(None).await.unwrap();
            server.await.unwrap();
        }
        assert!(store.read_after_async("live", None, 10).await.unwrap().is_empty());
        assert_eq!(db.query_i64("SELECT COUNT(*) FROM tako_replay_streams"), 0);
    }).await.unwrap();
}
