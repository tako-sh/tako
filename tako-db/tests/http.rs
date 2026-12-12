//! Protocol behavior through the HTTP handler.

use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http::{Request, StatusCode};
use http_body_util::{BodyExt, Full};
use serde_json::{Value, json};
use tako_db::http::{Access, DATABASE_HEADER, KEY_HEADER, SCOPE_HEADER, handle};
use tako_db::{Binding, DatabaseHost, DatabaseId, Home, HostConfig, generate_token, hash_token};

struct Harness {
    _dir: tempfile::TempDir,
    host: DatabaseHost,
    id: DatabaseId,
    token: String,
}

fn harness(config: HostConfig) -> Harness {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db.sqlite");
    DatabaseHost::create_file(&path).unwrap();
    let host = DatabaseHost::new(config);
    let id = DatabaseId::generate();
    host.register(id.clone(), path).unwrap();
    let token = generate_token();
    host.set_bindings(
        "shop/production",
        vec![Binding {
            token_hash: hash_token(&token),
            database: id.clone(),
            home: Home::Local,
        }],
    );
    Harness {
        _dir: dir,
        host,
        id,
        token,
    }
}

const PEER: &str = "127.0.0.1:40000";

async fn post(h: &Harness, path: &str, body: Value) -> (StatusCode, Value) {
    let request = Request::post(path)
        .header("authorization", format!("Bearer {}", h.token))
        .body(Full::new(Bytes::from(body.to_string())))
        .unwrap();
    send(&h.host, &Access::Apps, request).await
}

async fn send(
    host: &DatabaseHost,
    access: &Access,
    request: Request<Full<Bytes>>,
) -> (StatusCode, Value) {
    let peer: SocketAddr = PEER.parse().unwrap();
    let response = handle(host, access, peer, request).await;
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into()))
    };
    (status, value)
}

fn execute(sql: &str) -> Value {
    json!({"type": "execute", "stmt": {"sql": sql}})
}

async fn pipeline(h: &Harness, baton: Value, requests: Vec<Value>) -> Value {
    let (status, body) = post(
        h,
        "/v3/pipeline",
        json!({"baton": baton, "requests": requests}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

fn rows(result: &Value) -> &Value {
    &result["response"]["result"]["rows"]
}

#[tokio::test]
async fn version_probes_and_unknown_paths() {
    let h = harness(HostConfig::default());
    for path in ["/v2", "/v3"] {
        let request = Request::get(path).body(Full::new(Bytes::new())).unwrap();
        assert_eq!(
            send(&h.host, &Access::Apps, request).await.0,
            StatusCode::OK
        );
    }
    let request = Request::get("/v3-protobuf")
        .body(Full::new(Bytes::new()))
        .unwrap();
    assert_eq!(
        send(&h.host, &Access::Apps, request).await.0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn requires_a_valid_bearer_token() {
    let h = harness(HostConfig::default());
    let body = json!({"baton": null, "requests": [execute("SELECT 1")]}).to_string();
    let missing = Request::post("/v2/pipeline")
        .body(Full::new(Bytes::from(body.clone())))
        .unwrap();
    assert_eq!(
        send(&h.host, &Access::Apps, missing).await.0,
        StatusCode::UNAUTHORIZED
    );
    let wrong = Request::post("/v2/pipeline")
        .header("authorization", "Bearer nope")
        .body(Full::new(Bytes::from(body)))
        .unwrap();
    assert_eq!(
        send(&h.host, &Access::Apps, wrong).await.0,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn stateless_pipelines_close_their_stream() {
    let h = harness(HostConfig::default());
    let body = pipeline(
        &h,
        Value::Null,
        vec![
            execute("CREATE TABLE t (x)"),
            execute("INSERT INTO t VALUES (1)"),
            execute("SELECT x FROM t"),
            execute("SELECT * FROM missing"),
        ],
    )
    .await;
    assert_eq!(body["baton"], Value::Null);
    let results = body["results"].as_array().unwrap();
    assert_eq!(results[1]["response"]["result"]["affected_row_count"], 1);
    assert_eq!(
        rows(&results[2]),
        &json!([[{"type": "integer", "value": "1"}]])
    );
    assert_eq!(results[3]["type"], "error");
    assert_eq!(results[3]["error"]["code"], "SQLITE_ERROR");
    assert_eq!(h.host.open_streams(), 0);
}

#[tokio::test]
async fn interactive_transactions_span_requests_and_batons_are_single_use() {
    let h = harness(HostConfig::default());
    pipeline(&h, Value::Null, vec![execute("CREATE TABLE t (x)")]).await;
    let begin = pipeline(
        &h,
        Value::Null,
        vec![execute("BEGIN"), execute("INSERT INTO t VALUES (1)")],
    )
    .await;
    let baton = begin["baton"].clone();
    assert!(baton.is_string());
    assert_eq!(h.host.open_streams(), 1);

    let next = pipeline(&h, baton.clone(), vec![execute("INSERT INTO t VALUES (2)")]).await;
    let second = next["baton"].clone();
    assert_ne!(second, baton);

    // A baton from an older response is no longer valid.
    let (status, _) = post(
        &h,
        "/v3/pipeline",
        json!({"baton": baton, "requests": [execute("SELECT 1")]}),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let commit = pipeline(
        &h,
        second,
        vec![execute("COMMIT"), json!({"type": "close"})],
    )
    .await;
    assert_eq!(commit["baton"], Value::Null);
    assert_eq!(h.host.open_streams(), 0);
    let count = pipeline(&h, Value::Null, vec![execute("SELECT count(*) FROM t")]).await;
    assert_eq!(
        rows(&count["results"][0]),
        &json!([[{"type": "integer", "value": "2"}]])
    );
}

#[tokio::test]
async fn idle_streams_expire_and_roll_back() {
    let h = harness(HostConfig {
        stream_idle_timeout: Duration::from_millis(50),
        ..HostConfig::default()
    });
    pipeline(&h, Value::Null, vec![execute("CREATE TABLE t (x)")]).await;
    let begin = pipeline(
        &h,
        Value::Null,
        vec![
            execute("BEGIN IMMEDIATE"),
            execute("INSERT INTO t VALUES (1)"),
        ],
    )
    .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    h.host.expire_idle_streams();
    let (status, _) = post(
        &h,
        "/v3/pipeline",
        json!({"baton": begin["baton"], "requests": [execute("COMMIT")]}),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // The write lock was released and the insert rolled back.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let write = pipeline(
        &h,
        Value::Null,
        vec![
            execute("INSERT INTO t VALUES (2)"),
            execute("SELECT count(*) FROM t"),
        ],
    )
    .await;
    assert_eq!(
        rows(&write["results"][1]),
        &json!([[{"type": "integer", "value": "1"}]])
    );
}

#[tokio::test]
async fn stored_sql_keeps_the_stream_open() {
    let h = harness(HostConfig::default());
    let stored = pipeline(
        &h,
        Value::Null,
        vec![json!({"type": "store_sql", "sql_id": 7, "sql": "SELECT ? * 2"})],
    )
    .await;
    assert!(stored["baton"].is_string());
    let used = pipeline(
        &h,
        stored["baton"].clone(),
        vec![
            json!({"type": "execute", "stmt": {"sql_id": 7, "args": [{"type": "integer", "value": "21"}]}}),
            json!({"type": "close_sql", "sql_id": 7}),
            json!({"type": "execute", "stmt": {"sql_id": 7}}),
        ],
    )
    .await;
    assert_eq!(
        rows(&used["results"][0]),
        &json!([[{"type": "integer", "value": "42"}]])
    );
    assert_eq!(used["results"][2]["error"]["code"], "SQL_NOT_FOUND");
    assert_eq!(used["baton"], Value::Null);
}

#[tokio::test]
async fn version_two_rejects_version_three_requests_and_close_must_be_last() {
    let h = harness(HostConfig::default());
    let (status, _) = post(
        &h,
        "/v2/pipeline",
        json!({"baton": null, "requests": [{"type": "get_autocommit"}]}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let body = pipeline(&h, Value::Null, vec![json!({"type": "get_autocommit"})]).await;
    assert_eq!(body["results"][0]["response"]["is_autocommit"], true);
    let (status, _) = post(
        &h,
        "/v3/pipeline",
        json!({"baton": null, "requests": [{"type": "close"}, execute("SELECT 1")]}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = post(&h, "/v3/pipeline", json!({"nope": true})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn batches_follow_their_conditions() {
    let h = harness(HostConfig::default());
    pipeline(&h, Value::Null, vec![execute("CREATE TABLE t (x UNIQUE)")]).await;
    // The transaction pattern libSQL clients send for `client.batch()`.
    let batch = json!({"type": "batch", "batch": {"steps": [
        {"stmt": {"sql": "BEGIN"}},
        {"condition": {"type": "ok", "step": 0}, "stmt": {"sql": "INSERT INTO t VALUES (1)"}},
        {"condition": {"type": "ok", "step": 1}, "stmt": {"sql": "INSERT INTO t VALUES (1)"}},
        {"condition": {"type": "ok", "step": 2}, "stmt": {"sql": "COMMIT"}},
        {"condition": {"type": "not", "cond": {"type": "ok", "step": 3}}, "stmt": {"sql": "ROLLBACK"}},
    ]}});
    let body = pipeline(&h, Value::Null, vec![batch]).await;
    let result = &body["results"][0]["response"]["result"];
    assert!(result["step_results"][1].is_object());
    assert_eq!(
        result["step_errors"][2]["extended_code"],
        "SQLITE_CONSTRAINT_UNIQUE"
    );
    assert_eq!(result["step_results"][3], Value::Null);
    assert_eq!(result["step_errors"][3], Value::Null);
    assert!(result["step_results"][4].is_object());
    assert_eq!(body["baton"], Value::Null);
    let count = pipeline(&h, Value::Null, vec![execute("SELECT count(*) FROM t")]).await;
    assert_eq!(
        rows(&count["results"][0]),
        &json!([[{"type": "integer", "value": "0"}]])
    );

    let forward = json!({"type": "batch", "batch": {"steps": [
        {"condition": {"type": "ok", "step": 0}, "stmt": {"sql": "SELECT 1"}},
    ]}});
    let (status, _) = post(
        &h,
        "/v3/pipeline",
        json!({"baton": null, "requests": [forward]}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn cursors_stream_entries_and_keep_their_stream() {
    let h = harness(HostConfig::default());
    pipeline(
        &h,
        Value::Null,
        vec![
            execute("CREATE TABLE t (x)"),
            execute("INSERT INTO t VALUES (1), (2)"),
        ],
    )
    .await;
    let request = Request::post("/v3/cursor")
        .header("authorization", format!("Bearer {}", h.token))
        .body(Full::new(Bytes::from(
            json!({"baton": null, "batch": {"steps": [
                {"stmt": {"sql": "SELECT x FROM t ORDER BY x"}},
                {"stmt": {"sql": "SELECT * FROM missing"}},
                {"condition": {"type": "ok", "step": 1}, "stmt": {"sql": "SELECT 3"}},
            ]}})
            .to_string(),
        )))
        .unwrap();
    let response = handle(&h.host, &Access::Apps, PEER.parse().unwrap(), request).await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let lines: Vec<Value> = std::str::from_utf8(&bytes)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let baton = lines[0]["baton"].clone();
    assert!(baton.is_string());
    let kinds: Vec<&str> = lines[1..]
        .iter()
        .map(|l| l["type"].as_str().unwrap())
        .collect();
    assert_eq!(
        kinds,
        [
            "step_begin",
            "row",
            "row",
            "step_end",
            "step_error",
            "replication_index"
        ]
    );
    assert_eq!(lines[1]["cols"][0]["name"], "x");
    assert_eq!(lines[3]["row"][0]["value"], "2");
    assert_eq!(lines[5]["step"], 1);

    // The stream stays open after the cursor and continues with its baton.
    let next = pipeline(
        &h,
        baton,
        vec![execute("SELECT 1"), json!({"type": "close"})],
    )
    .await;
    assert_eq!(next["baton"], Value::Null);
    assert_eq!(h.host.open_streams(), 0);
}

#[tokio::test]
async fn paused_databases_are_unavailable_until_resumed() {
    let h = harness(HostConfig::default());
    let begin = pipeline(&h, Value::Null, vec![execute("BEGIN")]).await;
    let guard = h
        .host
        .pause(&h.id, "database is being restored")
        .await
        .unwrap();
    assert_eq!(h.host.open_streams(), 0, "pausing closes open streams");
    let (status, body) = post(
        &h,
        "/v3/pipeline",
        json!({"baton": null, "requests": [execute("SELECT 1")]}),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["error"], "database is being restored");
    drop(guard);
    let (status, _) = post(
        &h,
        "/v3/pipeline",
        json!({"baton": begin["baton"], "requests": [execute("COMMIT")]}),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    pipeline(&h, Value::Null, vec![execute("SELECT 1")]).await;
}

#[tokio::test]
async fn new_streams_beyond_the_limit_are_refused() {
    let h = harness(HostConfig {
        max_streams_per_database: 1,
        ..HostConfig::default()
    });
    pipeline(&h, Value::Null, vec![execute("BEGIN")]).await;
    let (status, _) = post(
        &h,
        "/v3/pipeline",
        json!({"baton": null, "requests": [execute("BEGIN")]}),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    // Stateless requests still run.
    pipeline(&h, Value::Null, vec![execute("SELECT 1")]).await;
}

#[tokio::test]
async fn committed_writes_are_reported_when_the_stream_limit_is_hit() {
    let h = harness(HostConfig {
        max_streams_per_database: 1,
        ..HostConfig::default()
    });
    let setup = pipeline(&h, Value::Null, vec![execute("CREATE TABLE t (x)")]).await;
    // Occupy the only stream slot.
    let begin = pipeline(&h, setup["baton"].clone(), vec![execute("BEGIN")]).await;
    assert!(begin["baton"].is_string(), "{begin}");
    // A new stream-holding pipeline whose autocommit write commits but whose
    // stream cannot be retained (limit) must still report its results: a
    // refusal would invite a retry that applies the insert twice.
    let (status, body) = post(
        &h,
        "/v3/pipeline",
        json!({"baton": null, "requests": [execute("INSERT INTO t VALUES (2)"), execute("BEGIN")]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["results"].as_array().unwrap().len(), 2, "{body}");
    assert!(body["baton"].is_null(), "{body}");
    let counted = pipeline(&h, Value::Null, vec![execute("SELECT x FROM t")]).await;
    assert_eq!(
        rows(&counted["results"][0]),
        &json!([[{"type": "integer", "value": "2"}]])
    );
}

#[tokio::test]
async fn committed_batch_and_sequence_steps_are_reported_when_the_stream_limit_is_hit() {
    let h = harness(HostConfig {
        max_streams_per_database: 1,
        ..HostConfig::default()
    });
    let setup = pipeline(&h, Value::Null, vec![execute("CREATE TABLE t (x)")]).await;
    pipeline(&h, setup["baton"].clone(), vec![execute("BEGIN")]).await;
    // One batch request whose INSERT commits mid-batch but which ends inside
    // a transaction: retention fails (limit), yet the committed insert must
    // be reported, not refused for a retry that would apply it twice.
    let steps = vec![
        json!({"stmt": {"sql": "INSERT INTO t VALUES (3)"}}),
        json!({"stmt": {"sql": "BEGIN"}}),
    ];
    let (status, body) = post(
        &h,
        "/v3/pipeline",
        json!({"baton": null, "requests": [{"type": "batch", "batch": {"steps": steps}}]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["baton"].is_null(), "{body}");
    let result = &body["results"][0]["response"]["result"];
    assert_eq!(result["step_errors"], json!([null, null]), "{body}");
    assert!(result["step_results"][0].is_object(), "{body}");
    // Same for a sequence whose INSERT commits before its BEGIN.
    let (status, body) = post(
        &h,
        "/v3/pipeline",
        json!({"baton": null, "requests": [{"type": "sequence", "sql": "INSERT INTO t VALUES (4); BEGIN;"}]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["baton"].is_null(), "{body}");
    let counted = pipeline(&h, Value::Null, vec![execute("SELECT x FROM t")]).await;
    assert_eq!(
        rows(&counted["results"][0]),
        &json!([
            [{"type": "integer", "value": "3"}],
            [{"type": "integer", "value": "4"}]
        ])
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn cursors_whose_client_stops_reading_give_up_their_slot() {
    let h = harness(HostConfig {
        cursor_send_timeout: Duration::from_millis(500),
        max_concurrent_per_database: 1,
        ..HostConfig::default()
    });
    let request = Request::post("/v3/cursor")
        .header("authorization", format!("Bearer {}", h.token))
        .body(Full::new(Bytes::from(
            json!({"baton": null, "batch": {"steps": [
                {"stmt": {"sql": "BEGIN"}},
                {"stmt": {"sql": "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n LIMIT 100000) SELECT i FROM n"}},
            ]}})
            .to_string(),
        )))
        .unwrap();
    let response = handle(&h.host, &Access::Apps, PEER.parse().unwrap(), request).await;
    assert_eq!(response.status(), StatusCode::OK);
    // The response is not read. While the cursor waits for its client, it
    // holds the database's only request slot, which administrators share.
    let waiting = tokio::time::timeout(
        Duration::from_millis(100),
        h.host.admin_query(&h.id, "SELECT 1".into(), 10),
    )
    .await;
    assert!(waiting.is_err(), "the query waits for the cursor's slot");
    // So does an app request, before its body is read.
    let app_request = tokio::time::timeout(
        Duration::from_millis(100),
        post(
            &h,
            "/v3/pipeline",
            json!({"baton": null, "requests": [execute("SELECT 1")]}),
        ),
    )
    .await;
    assert!(app_request.is_err(), "the request waits for a slot");
    let query = h
        .host
        .admin_query(&h.id, "SELECT 1".into(), 10)
        .await
        .unwrap();
    assert_eq!(query.rows.len(), 1);
    assert_eq!(h.host.open_streams(), 0, "the cursor's stream is closed");
    // The client sees a failed response rather than a complete one.
    assert!(response.into_body().collect().await.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn requests_whose_body_stalls_give_up_their_slot() {
    use futures_util::StreamExt;
    let h = harness(HostConfig {
        request_body_timeout: Duration::from_millis(300),
        max_concurrent_per_database: 1,
        ..HostConfig::default()
    });
    // The body starts but never finishes.
    let chunk = http_body::Frame::data(Bytes::from_static(b"{\"baton\": null,"));
    let stream =
        futures_util::stream::once(async move { Ok::<_, std::convert::Infallible>(chunk) })
            .chain(futures_util::stream::pending());
    let request = Request::post("/v3/pipeline")
        .header("authorization", format!("Bearer {}", h.token))
        .body(http_body_util::StreamBody::new(stream))
        .unwrap();
    let stalled = handle(&h.host, &Access::Apps, PEER.parse().unwrap(), request);
    let (stalled, query) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(stalled, async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            h.host.admin_query(&h.id, "SELECT 1".into(), 10).await
        })
    })
    .await
    .expect("the stalled request times out");
    assert_eq!(stalled.status(), StatusCode::REQUEST_TIMEOUT);
    assert_eq!(query.unwrap().rows.len(), 1, "the slot is released");
}

#[tokio::test]
async fn repeated_results_count_their_columns_against_the_response_limit() {
    let h = harness(HostConfig {
        max_response_bytes: 64 * 1024,
        ..HostConfig::default()
    });
    // A stored statement with a 10 KiB column name, executed by id: each
    // request is small, but each result repeats the name. Results past the
    // limit become small errors.
    let alias = "c".repeat(10 * 1024);
    let mut requests =
        vec![json!({"type": "store_sql", "sql_id": 1, "sql": format!("SELECT 1 AS \"{alias}\"")})];
    requests.extend((0..10).map(|_| json!({"type": "execute", "stmt": {"sql_id": 1}})));
    let body = pipeline(&h, Value::Null, requests).await;
    let results = body["results"].as_array().unwrap();
    assert_eq!(results[1]["type"], "ok", "the first results fit");
    let last = &results[10];
    assert_eq!(last["type"], "error", "{last}");
    assert_eq!(last["error"]["code"], "RESPONSE_TOO_LARGE");
    let size = serde_json::to_vec(&body).unwrap().len();
    assert!(
        size < 2 * 64 * 1024,
        "the response stays near its limit: {size}"
    );
}

#[tokio::test]
async fn pipelines_whose_errors_outgrow_the_response_limit_fail() {
    let h = harness(HostConfig {
        max_response_bytes: 4 * 1024,
        ..HostConfig::default()
    });
    // Each result is small, but there are many: once even the errors that
    // replace them no longer fit, the whole request fails.
    let requests: Vec<Value> = (0..1000)
        .map(|_| json!({"type": "get_autocommit"}))
        .collect();
    let (status, body) = post(
        &h,
        "/v3/pipeline",
        json!({"baton": null, "requests": requests}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(h.host.open_streams(), 0);
}

#[tokio::test]
async fn cursor_rows_larger_than_a_response_are_refused() {
    let h = harness(HostConfig {
        max_response_bytes: 4 * 1024,
        ..HostConfig::default()
    });
    let request = Request::post("/v3/cursor")
        .header("authorization", format!("Bearer {}", h.token))
        .body(Full::new(Bytes::from(
            json!({"baton": null, "batch": {"steps": [
                {"stmt": {"sql": "SELECT randomblob(16384)"}},
                {"stmt": {"sql": "SELECT 1"}},
            ]}})
            .to_string(),
        )))
        .unwrap();
    let response = handle(&h.host, &Access::Apps, PEER.parse().unwrap(), request).await;
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let lines: Vec<Value> = std::str::from_utf8(&bytes)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let error = lines
        .iter()
        .find(|line| line["type"] == "step_error")
        .expect("the oversized row fails its step");
    assert_eq!(error["error"]["code"], "RESPONSE_TOO_LARGE");
    assert!(
        lines
            .iter()
            .any(|line| line["type"] == "row" && line["row"][0]["value"] == "1"),
        "later steps still run: {lines:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn closing_waits_for_requests_still_running() {
    let h = harness(HostConfig::default());
    // An admitted request whose body has not finished keeps the database
    // active, as a slow statement would.
    let (tx, rx) =
        tokio::sync::mpsc::channel::<Result<http_body::Frame<Bytes>, std::convert::Infallible>>(1);
    let body = tokio_stream_from(rx);
    let request = Request::post("/v3/pipeline")
        .header("authorization", format!("Bearer {}", h.token))
        .body(http_body_util::StreamBody::new(body))
        .unwrap();
    let host = h.host.clone();
    let running =
        tokio::spawn(
            async move { handle(&host, &Access::Apps, PEER.parse().unwrap(), request).await },
        );
    tokio::time::sleep(Duration::from_millis(100)).await;
    let closing = tokio::spawn({
        let host = h.host.clone();
        async move { host.close_all().await }
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        !closing.is_finished(),
        "closing waits for the running request"
    );
    let rest = json!({"baton": null, "requests": [execute("SELECT 1")]}).to_string();
    tx.send(Ok(http_body::Frame::data(Bytes::from(rest))))
        .await
        .unwrap();
    drop(tx);
    running.await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), closing)
        .await
        .expect("closing finishes once the request does")
        .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn requests_waiting_for_a_slot_do_not_start_once_closing_begins() {
    let h = harness(HostConfig {
        max_concurrent_per_database: 1,
        ..HostConfig::default()
    });
    // The first request takes the only slot and holds it.
    let (tx, rx) =
        tokio::sync::mpsc::channel::<Result<http_body::Frame<Bytes>, std::convert::Infallible>>(1);
    let request = Request::post("/v3/pipeline")
        .header("authorization", format!("Bearer {}", h.token))
        .body(http_body_util::StreamBody::new(tokio_stream_from(rx)))
        .unwrap();
    let host = h.host.clone();
    let running =
        tokio::spawn(
            async move { handle(&host, &Access::Apps, PEER.parse().unwrap(), request).await },
        );
    tokio::time::sleep(Duration::from_millis(100)).await;
    // The second has found the database and waits for the slot.
    let request = Request::post("/v3/pipeline")
        .header("authorization", format!("Bearer {}", h.token))
        .body(Full::new(Bytes::from(
            json!({"baton": null, "requests": [execute("CREATE TABLE late (x)")]}).to_string(),
        )))
        .unwrap();
    let host = h.host.clone();
    let waiting =
        tokio::spawn(
            async move { handle(&host, &Access::Apps, PEER.parse().unwrap(), request).await },
        );
    tokio::time::sleep(Duration::from_millis(100)).await;
    let closing = tokio::spawn({
        let host = h.host.clone();
        async move { host.close_all().await }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    let rest = json!({"baton": null, "requests": [execute("SELECT 1")]}).to_string();
    tx.send(Ok(http_body::Frame::data(Bytes::from(rest))))
        .await
        .unwrap();
    drop(tx);
    assert_eq!(running.await.unwrap().status(), StatusCode::OK);
    let waiting = tokio::time::timeout(Duration::from_secs(5), waiting)
        .await
        .expect("the waiting request ends")
        .unwrap();
    assert_eq!(waiting.status(), StatusCode::SERVICE_UNAVAILABLE);
    tokio::time::timeout(Duration::from_secs(5), closing)
        .await
        .expect("closing finishes")
        .unwrap();
    let connection = rusqlite::Connection::open(h._dir.path().join("db.sqlite")).unwrap();
    let tables: i64 = connection
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE name = 'late'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(tables, 0, "the waiting request never ran");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_database_busy_past_the_timeout_keeps_its_lock_until_its_requests_end() {
    let h = harness(HostConfig {
        pause_timeout: Duration::from_millis(200),
        ..HostConfig::default()
    });
    let lock = h._dir.path().join("db.sqlite.lock");
    let exclusive = || {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock)
            .unwrap();
        file.try_lock().is_ok()
    };
    let (tx, rx) =
        tokio::sync::mpsc::channel::<Result<http_body::Frame<Bytes>, std::convert::Infallible>>(1);
    let request = Request::post("/v3/pipeline")
        .header("authorization", format!("Bearer {}", h.token))
        .body(http_body_util::StreamBody::new(tokio_stream_from(rx)))
        .unwrap();
    let host = h.host.clone();
    let running =
        tokio::spawn(
            async move { handle(&host, &Access::Apps, PEER.parse().unwrap(), request).await },
        );
    tokio::time::sleep(Duration::from_millis(100)).await;
    // Closing gives up waiting, but the file stays locked: a successor
    // cannot replace it under the request still running.
    h.host.close_all().await;
    assert!(!exclusive(), "the running request still holds the file");
    let rest = json!({"baton": null, "requests": [execute("SELECT 1")]}).to_string();
    tx.send(Ok(http_body::Frame::data(Bytes::from(rest))))
        .await
        .unwrap();
    drop(tx);
    running.await.unwrap();
    let mut released = false;
    for _ in 0..50 {
        if exclusive() {
            released = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(released, "the lock is released once the request ends");
}

fn tokio_stream_from<T: Send + 'static>(
    mut rx: tokio::sync::mpsc::Receiver<T>,
) -> impl futures_util::Stream<Item = T> + Send + Sync {
    futures_util::stream::poll_fn(move |cx| rx.poll_recv(cx))
}

#[tokio::test]
async fn pipelines_of_too_many_items_are_refused_while_parsed() {
    let h = harness(HostConfig::default());
    let max = tako_db::proto::MAX_REQUEST_ITEMS;
    let requests: Vec<Value> = (0..=max)
        .map(|_| json!({"type": "get_autocommit"}))
        .collect();
    let (status, body) = post(
        &h,
        "/v3/pipeline",
        json!({"baton": null, "requests": requests}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    // Batch steps count too, across the whole request.
    let steps: Vec<Value> = (0..=max)
        .map(|_| json!({"stmt": {"sql": "SELECT 1"}}))
        .collect();
    let (status, _) = post(
        &h,
        "/v3/pipeline",
        json!({"baton": null, "requests": [{"type": "batch", "batch": {"steps": steps}}]}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    // So do the terms of a step's condition.
    let conds: Vec<Value> = (0..=max)
        .map(|_| json!({"type": "is_autocommit"}))
        .collect();
    let (status, _) = post(
        &h,
        "/v3/pipeline",
        json!({"baton": null, "requests": [{"type": "batch", "batch": {"steps": [
            {"condition": {"type": "and", "conds": conds}, "stmt": {"sql": "SELECT 1"}},
        ]}}]}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    // At the limit, the request runs.
    let requests: Vec<Value> = (0..max)
        .map(|_| json!({"type": "get_autocommit"}))
        .collect();
    let (status, _) = post(
        &h,
        "/v3/pipeline",
        json!({"baton": null, "requests": requests}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test(flavor = "multi_thread")]
async fn requests_waiting_for_a_slot_give_up() {
    use futures_util::StreamExt;
    let h = harness(HostConfig {
        max_concurrent_per_database: 1,
        admission_timeout: Duration::from_millis(300),
        request_body_timeout: Duration::from_secs(5),
        pause_timeout: Duration::from_millis(500),
        ..HostConfig::default()
    });
    // The only slot is held by a request whose body never finishes.
    let chunk = http_body::Frame::data(Bytes::from_static(b"{"));
    let stream =
        futures_util::stream::once(async move { Ok::<_, std::convert::Infallible>(chunk) })
            .chain(futures_util::stream::pending());
    let request = Request::post("/v3/pipeline")
        .header("authorization", format!("Bearer {}", h.token))
        .body(http_body_util::StreamBody::new(stream))
        .unwrap();
    let host = h.host.clone();
    let holder =
        tokio::spawn(
            async move { handle(&host, &Access::Apps, PEER.parse().unwrap(), request).await },
        );
    tokio::time::sleep(Duration::from_millis(50)).await;
    // A second request waits for the slot, then gives up.
    let (status, _) = post(
        &h,
        "/v3/pipeline",
        json!({"baton": null, "requests": [execute("SELECT 1")]}),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    holder.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn pipeline_responses_hold_the_hosts_buffer_budget_until_sent() {
    let h = harness(HostConfig {
        max_buffered_bytes: 1024 * 1024,
        max_request_bytes: 4 * 1024,
        admission_timeout: Duration::from_millis(300),
        ..HostConfig::default()
    });
    // Each result is 600 KB: within the response limit, but two do not fit
    // the host's budget at once.
    let large = || json!({"baton": null, "requests": [execute("SELECT hex(zeroblob(300000))")]});
    let request = Request::post("/v3/pipeline")
        .header("authorization", format!("Bearer {}", h.token))
        .body(Full::new(Bytes::from(large().to_string())))
        .unwrap();
    // A response its client has not read yet keeps its bytes reserved.
    let unread = handle(&h.host, &Access::Apps, PEER.parse().unwrap(), request).await;
    assert_eq!(unread.status(), StatusCode::OK);
    let (status, _) = post(&h, "/v3/pipeline", large()).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    // Small results still fit.
    pipeline(&h, Value::Null, vec![execute("SELECT 1")]).await;
    // Once the response is sent, its bytes return.
    let sent = unread.into_body().collect().await.unwrap().to_bytes();
    assert!(sent.len() > 600_000);
    let (status, _) = post(&h, "/v3/pipeline", large()).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_batch_stops_once_its_step_results_reach_the_response_limit() {
    let h = harness(HostConfig {
        max_response_bytes: 8 * 1024,
        ..HostConfig::default()
    });
    pipeline(&h, Value::Null, vec![execute("CREATE TABLE t (x)")]).await;
    // Every step's result is small, but together they outgrow the limit:
    // the batch stops where they do, and later steps do not run.
    let steps: Vec<Value> = (0..200)
        .map(|_| json!({"stmt": {"sql": "INSERT INTO t VALUES (1) RETURNING x AS a_long_column_name"}}))
        .collect();
    let (status, body) = post(
        &h,
        "/v3/pipeline",
        json!({"baton": null, "requests": [{"type": "batch", "batch": {"steps": steps}}]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let result = &body["results"][0]["response"]["result"];
    let errors = result["step_errors"].as_array().unwrap();
    assert_eq!(errors.len(), 200);
    let stopped = errors
        .iter()
        .position(|error| !error.is_null())
        .expect("a step reports the limit");
    assert_eq!(errors[stopped]["code"], "RESPONSE_TOO_LARGE", "{body}");
    assert!(stopped > 0 && stopped < 199, "stopped at step {stopped}");
    assert!(result["step_results"][stopped + 1].is_null());
    let rows = pipeline(&h, Value::Null, vec![execute("SELECT count(*) FROM t")]).await;
    // The failing step rolled back (its insert is not committed behind the
    // reported error), and the steps after it did not run.
    assert_eq!(
        rows["results"][0]["response"]["result"]["rows"][0][0]["value"],
        stopped.to_string(),
        "the steps after the failing step did not run"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_full_response_still_reports_changes_a_pipeline_committed() {
    let h = harness(HostConfig {
        max_response_bytes: 4 * 1024,
        ..HostConfig::default()
    });
    pipeline(&h, Value::Null, vec![execute("CREATE TABLE t (x)")]).await;
    // Each insert commits on its own; their results together outgrow the
    // response before the last of them has run.
    let requests: Vec<Value> = (0..60)
        .map(|_| execute("INSERT INTO t VALUES (1)"))
        .collect();
    let (status, body) = post(
        &h,
        "/v3/pipeline",
        json!({"baton": null, "requests": requests}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let results = body["results"].as_array().unwrap();
    assert_eq!(results.len(), 60);
    let first_error = results
        .iter()
        .position(|result| result["type"] == "error")
        .expect("the response reached its limit");
    assert!(first_error > 0, "{body}");
    // The request that reached the limit either did not run, or ran and says
    // its result did not fit; every later one did not run.
    let message = |index: usize| results[index]["error"]["message"].as_str().unwrap_or("");
    let last_ran = message(first_error).contains("ran, but");
    assert!(
        last_ran || message(first_error).starts_with("not run"),
        "{body}"
    );
    assert!(
        (first_error + 1..results.len()).all(|index| message(index).starts_with("not run")),
        "{body}"
    );
    // Exactly the requests reported as run were applied.
    let rows = pipeline(&h, Value::Null, vec![execute("SELECT count(*) FROM t")]).await;
    assert_eq!(
        rows["results"][0]["response"]["result"]["rows"][0][0]["value"],
        (first_error + usize::from(last_ran)).to_string()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_busy_host_still_reports_changes_a_pipeline_committed() {
    let h = harness(HostConfig {
        max_buffered_bytes: 1024 * 1024,
        max_request_bytes: 4 * 1024,
        admission_timeout: Duration::from_millis(300),
        ..HostConfig::default()
    });
    pipeline(&h, Value::Null, vec![execute("CREATE TABLE t (x)")]).await;
    let large = "SELECT hex(zeroblob(300000))";
    // An unread response holds most of the host's buffer.
    let request = Request::post("/v3/pipeline")
        .header("authorization", format!("Bearer {}", h.token))
        .body(Full::new(Bytes::from(
            json!({"baton": null, "requests": [execute(large)]}).to_string(),
        )))
        .unwrap();
    let unread = handle(&h.host, &Access::Apps, PEER.parse().unwrap(), request).await;
    assert_eq!(unread.status(), StatusCode::OK);
    // Without a committed change, the pipeline is told to retry.
    let (status, _) = post(
        &h,
        "/v3/pipeline",
        json!({"baton": null, "requests": [execute(large)]}),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    // With one, its results come back instead, and what did not run says so.
    let (status, body) = post(
        &h,
        "/v3/pipeline",
        json!({"baton": null, "requests": [
            execute("INSERT INTO t VALUES (1)"),
            execute(large),
            execute("INSERT INTO t VALUES (2)"),
        ]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let results = body["results"].as_array().unwrap();
    assert_eq!(results.len(), 3);
    assert_eq!(results[0]["type"], "ok", "{body}");
    assert_eq!(results[1]["type"], "error", "{body}");
    assert_eq!(results[2]["error"]["code"], "HOST_BUSY", "{body}");
    drop(unread);
    let rows = pipeline(&h, Value::Null, vec![execute("SELECT count(*) FROM t")]).await;
    assert_eq!(
        rows["results"][0]["response"]["result"]["rows"][0][0]["value"],
        "1"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn request_bodies_share_the_hosts_buffer_budget() {
    use futures_util::StreamExt;
    let h = harness(HostConfig {
        max_buffered_bytes: 1024,
        admission_timeout: Duration::from_millis(300),
        ..HostConfig::default()
    });
    // A request that declares the whole budget holds it while its body
    // arrives.
    let chunk = http_body::Frame::data(Bytes::from_static(b"{"));
    let stream =
        futures_util::stream::once(async move { Ok::<_, std::convert::Infallible>(chunk) })
            .chain(futures_util::stream::pending());
    let request = Request::post("/v3/pipeline")
        .header("authorization", format!("Bearer {}", h.token))
        .header("content-length", "1024")
        .body(http_body_util::StreamBody::new(stream))
        .unwrap();
    let host = h.host.clone();
    let holder =
        tokio::spawn(
            async move { handle(&host, &Access::Apps, PEER.parse().unwrap(), request).await },
        );
    tokio::time::sleep(Duration::from_millis(50)).await;
    // Another request has a free slot but no budget left, and gives up.
    let (status, _) = post(
        &h,
        "/v3/pipeline",
        json!({"baton": null, "requests": [execute("SELECT 1")]}),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    holder.abort();
}

#[tokio::test]
async fn bodies_declared_too_large_are_refused_before_they_are_read() {
    let h = harness(HostConfig {
        max_request_bytes: 64,
        ..HostConfig::default()
    });
    let request = Request::post("/v3/pipeline")
        .header("authorization", format!("Bearer {}", h.token))
        .header("content-length", "100000")
        .body(Full::new(Bytes::from_static(b"{}")))
        .unwrap();
    assert_eq!(
        send(&h.host, &Access::Apps, request).await.0,
        StatusCode::PAYLOAD_TOO_LARGE
    );
}

#[tokio::test]
async fn oversized_requests_are_refused() {
    let h = harness(HostConfig {
        max_request_bytes: 64,
        ..HostConfig::default()
    });
    let (status, _) = post(
        &h,
        "/v3/pipeline",
        json!({"baton": null, "requests": [execute(&"x".repeat(200))]}),
    )
    .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
}

#[tokio::test]
async fn snapshots_track_changes() {
    let h = harness(HostConfig::default());
    let dir = tempfile::tempdir().unwrap();
    assert!(
        h.host.has_changes(&h.id),
        "a fresh host does not know the history"
    );
    h.host
        .snapshot(&h.id, &dir.path().join("a.sqlite"))
        .await
        .unwrap();
    assert!(!h.host.has_changes(&h.id));
    pipeline(&h, Value::Null, vec![execute("SELECT 1")]).await;
    assert!(!h.host.has_changes(&h.id), "reads do not count as changes");
    pipeline(&h, Value::Null, vec![execute("CREATE TABLE t (x)")]).await;
    assert!(h.host.has_changes(&h.id));
}

fn raw_request(token: &str, body: &Value) -> Vec<u8> {
    raw_request_to("/v3/pipeline", token, body)
}

fn raw_request_to(path: &str, token: &str, body: &Value) -> Vec<u8> {
    let body = body.to_string();
    format!(
        "POST {path} HTTP/1.1\r\nhost: db\r\nauthorization: Bearer {token}\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

async fn serve_apps(host: &DatabaseHost) -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(tako_db::http::serve(host.clone(), listener, Access::Apps));
    (address, server)
}

#[tokio::test(flavor = "multi_thread")]
async fn idle_connections_are_bounded_and_closed() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let h = harness(HostConfig {
        max_connections: 2,
        idle_connection_timeout: Duration::from_millis(500),
        ..HostConfig::default()
    });
    let (address, server) = serve_apps(&h.host).await;
    // Two connections that never send a request take every slot.
    let mut idle = Vec::new();
    for _ in 0..2 {
        idle.push(tokio::net::TcpStream::connect(address).await.unwrap());
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mut third = tokio::net::TcpStream::connect(address).await.unwrap();
    third
        .write_all(&raw_request(
            &h.token,
            &json!({"baton": null, "requests": [execute("SELECT 1")]}),
        ))
        .await
        .unwrap();
    let mut response = vec![0u8; 4096];
    let early = tokio::time::timeout(Duration::from_millis(200), third.read(&mut response)).await;
    assert!(early.is_err(), "the third connection waits to be accepted");
    // The idle ones are closed, and the third is then served.
    let read = tokio::time::timeout(Duration::from_secs(5), third.read(&mut response))
        .await
        .expect("the third connection is served once the idle ones close")
        .unwrap();
    assert!(response[..read].starts_with(b"HTTP/1.1 200"));
    for mut connection in idle {
        let mut buf = [0u8; 16];
        let closed = tokio::time::timeout(Duration::from_secs(5), connection.read(&mut buf))
            .await
            .expect("the idle connection is closed");
        assert!(matches!(closed, Ok(0) | Err(_)));
    }
    server.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_that_stops_reading_releases_its_response() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let stall = Duration::from_secs(3);
    let h = harness(HostConfig {
        max_buffered_bytes: 32 * 1024 * 1024,
        max_request_bytes: 4 * 1024,
        write_stall_timeout: stall,
        ..HostConfig::default()
    });
    let (address, server) = serve_apps(&h.host).await;
    // A 20 MB result, more than the sockets between client and server hold.
    let large = json!({"baton": null, "requests": [execute("SELECT hex(zeroblob(10000000))")]});
    let mut stalled = tokio::net::TcpStream::connect(address).await.unwrap();
    stalled
        .write_all(&raw_request(&h.token, &large))
        .await
        .unwrap();
    // Its response has started: it holds its bytes from here on. (A
    // request racing it could otherwise take them first.)
    let mut head = [0u8; 12];
    tokio::time::timeout(Duration::from_secs(10), stalled.read_exact(&mut head))
        .await
        .expect("the response starts")
        .unwrap();
    assert_eq!(&head, b"HTTP/1.1 200");
    // While the rest waits to be read, another does not fit.
    let started = std::time::Instant::now();
    let mut busy = false;
    while started.elapsed() < stall {
        let (status, _) = post(&h, "/v3/pipeline", large.clone()).await;
        if status == StatusCode::SERVICE_UNAVAILABLE {
            busy = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(busy, "the unread response holds the buffer");
    // Its connection is closed once writing stalls, and the bytes return.
    let mut served = false;
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let (status, _) = post(&h, "/v3/pipeline", large.clone()).await;
        if status == StatusCode::OK {
            served = true;
            break;
        }
    }
    assert!(served, "the stalled response is dropped");
    drop(stalled);
    server.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn cursor_rows_stay_reserved_until_they_are_written() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let stall = Duration::from_secs(3);
    let h = harness(HostConfig {
        max_buffered_bytes: 32 * 1024 * 1024,
        max_request_bytes: 4 * 1024,
        write_stall_timeout: stall,
        ..HostConfig::default()
    });
    let (address, server) = serve_apps(&h.host).await;
    // A cursor whose one row is 20 MB, more than the sockets hold.
    let cursor = json!({"baton": null, "batch": {"steps": [
        {"stmt": {"sql": "SELECT hex(zeroblob(10000000))"}},
    ]}});
    let mut stalled = tokio::net::TcpStream::connect(address).await.unwrap();
    stalled
        .write_all(&raw_request_to("/v3/cursor", &h.token, &cursor))
        .await
        .unwrap();
    let mut head = [0u8; 12];
    tokio::time::timeout(Duration::from_secs(10), stalled.read_exact(&mut head))
        .await
        .expect("the cursor starts")
        .unwrap();
    assert_eq!(&head, b"HTTP/1.1 200");
    // Reading part of the row shows it has left the cursor's queue for the
    // connection, which has not written the rest.
    let mut part = vec![0u8; 256 * 1024];
    tokio::time::timeout(Duration::from_secs(20), stalled.read_exact(&mut part))
        .await
        .expect("the row starts")
        .unwrap();
    // It still counts, so a large pipeline result does not fit.
    let large = json!({"baton": null, "requests": [execute("SELECT hex(zeroblob(10000000))")]});
    let started = std::time::Instant::now();
    let mut busy = false;
    while started.elapsed() < stall {
        let (status, _) = post(&h, "/v3/pipeline", large.clone()).await;
        if status == StatusCode::SERVICE_UNAVAILABLE {
            busy = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(busy, "the unwritten row holds the buffer");
    // Once writing stalls long enough, the connection and its row go.
    let mut served = false;
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let (status, _) = post(&h, "/v3/pipeline", large.clone()).await;
        if status == StatusCode::OK {
            served = true;
            break;
        }
    }
    assert!(served, "the stalled cursor's row is released");
    drop(stalled);
    server.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn closing_ends_open_connections_and_refuses_with_a_retryable_status() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let h = harness(HostConfig::default());
    let (address, server) = serve_apps(&h.host).await;
    let mut connection = tokio::net::TcpStream::connect(address).await.unwrap();
    connection
        .write_all(&raw_request(
            &h.token,
            &json!({"baton": null, "requests": [execute("SELECT 1")]}),
        ))
        .await
        .unwrap();
    let mut head = [0u8; 12];
    connection.read_exact(&mut head).await.unwrap();
    assert_eq!(&head, b"HTTP/1.1 200");
    // The kept-alive connection is closed once the host stops serving, so
    // its client reconnects to whichever process serves the databases now.
    h.host.close_all().await;
    let mut rest = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), connection.read_to_end(&mut rest))
        .await
        .expect("the connection is closed")
        .unwrap();
    // A request that still reaches this host is told to retry, not that its
    // token is invalid.
    let (status, _) = post(
        &h,
        "/v3/pipeline",
        json!({"baton": null, "requests": [execute("SELECT 1")]}),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    server.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stream_closed_while_its_request_runs_reports_the_rollback() {
    let h = harness(HostConfig {
        pause_timeout: Duration::from_millis(100),
        ..HostConfig::default()
    });
    let begin = pipeline(
        &h,
        Value::Null,
        vec![
            execute("CREATE TABLE t (x)"),
            execute("BEGIN"),
            execute("INSERT INTO t VALUES (1)"),
        ],
    )
    .await;
    let baton = begin["baton"].clone();
    // A slow statement in the open transaction; the host closes meanwhile.
    let slow = "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n LIMIT 5000000) SELECT count(*) FROM n";
    let request = post(
        &h,
        "/v3/pipeline",
        json!({"baton": baton, "requests": [execute(slow)]}),
    );
    let (result, ()) = tokio::join!(request, async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        h.host.close_all().await;
    });
    let (status, body) = result;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert!(body.to_string().contains("rolled back"), "{body}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stream_opened_while_the_host_closes_is_not_kept() {
    let h = harness(HostConfig {
        pause_timeout: Duration::from_millis(100),
        ..HostConfig::default()
    });
    pipeline(&h, Value::Null, vec![execute("CREATE TABLE t (x)")]).await;
    // A new stream opens a transaction and runs a slow statement; the host
    // closes, and stops waiting for it, before it finishes.
    let slow = "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n LIMIT 5000000) SELECT count(*) FROM n";
    let request = post(
        &h,
        "/v3/pipeline",
        json!({"baton": null, "requests": [
            execute("BEGIN"),
            execute("INSERT INTO t VALUES (1)"),
            execute(slow),
        ]}),
    );
    let (result, ()) = tokio::join!(request, async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        h.host.close_all().await;
    });
    let (status, body) = result;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert!(body.to_string().contains("rolled back"), "{body}");
    // No baton was handed out, and no connection stays open for one.
    assert_eq!(h.host.open_streams(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cursor_whose_stream_is_closed_while_it_runs_fails() {
    let h = harness(HostConfig {
        pause_timeout: Duration::from_millis(100),
        ..HostConfig::default()
    });
    pipeline(&h, Value::Null, vec![execute("CREATE TABLE t (x)")]).await;
    let slow = "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n LIMIT 5000000) SELECT count(*) FROM n";
    let request = Request::post("/v3/cursor")
        .header("authorization", format!("Bearer {}", h.token))
        .body(Full::new(Bytes::from(
            json!({"baton": null, "batch": {"steps": [
                {"stmt": {"sql": "BEGIN"}},
                {"stmt": {"sql": "INSERT INTO t VALUES (1)"}},
                {"stmt": {"sql": slow}},
            ]}})
            .to_string(),
        )))
        .unwrap();
    let response = handle(&h.host, &Access::Apps, PEER.parse().unwrap(), request).await;
    assert_eq!(response.status(), StatusCode::OK);
    // The host closes while the slow step runs, which rolls back the insert.
    tokio::time::sleep(Duration::from_millis(100)).await;
    h.host.close_all().await;
    let body = tokio::time::timeout(Duration::from_secs(30), response.into_body().collect())
        .await
        .expect("the cursor ends");
    assert!(
        body.is_err(),
        "the body fails instead of ending as if complete"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn administrator_queries_wait_for_a_slot_only_as_long_as_apps_do() {
    let h = harness(HostConfig {
        max_concurrent_per_database: 1,
        admission_timeout: Duration::from_millis(300),
        ..HostConfig::default()
    });
    // A request whose body never finishes holds the only slot.
    let (tx, rx) =
        tokio::sync::mpsc::channel::<Result<http_body::Frame<Bytes>, std::convert::Infallible>>(1);
    let request = Request::post("/v3/pipeline")
        .header("authorization", format!("Bearer {}", h.token))
        .body(http_body_util::StreamBody::new(tokio_stream_from(rx)))
        .unwrap();
    let host = h.host.clone();
    let holder =
        tokio::spawn(
            async move { handle(&host, &Access::Apps, PEER.parse().unwrap(), request).await },
        );
    tokio::time::sleep(Duration::from_millis(100)).await;
    let waited = tokio::time::timeout(
        Duration::from_secs(5),
        h.host.admin_query(&h.id, "SELECT 1".into(), 10),
    )
    .await
    .expect("the query gives up");
    assert!(waited.is_err(), "no slot became free");
    drop(tx);
    holder.abort();
}

#[tokio::test]
async fn statement_arguments_count_toward_the_request_item_limit() {
    let h = harness(HostConfig::default());
    // Small values, but more of them than a request may hold.
    let args: Vec<Value> = (0..70_000).map(|_| json!({"type": "null"})).collect();
    let (status, body) = post(
        &h,
        "/v3/pipeline",
        json!({"baton": null, "requests": [{"type": "execute", "stmt": {"sql": "SELECT 1", "args": args}}]}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}

#[tokio::test]
async fn forwards_requests_to_the_server_that_hosts_the_database() {
    // The home server hosts the database and grants it to shop/production.
    let home = harness(HostConfig::default());
    let key = generate_token();
    home.host
        .set_remote_grants("shop/production", BTreeSet::from([home.id.clone()]), &key);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = listener.local_addr().unwrap();
    let allow: Arc<dyn Fn(std::net::IpAddr) -> bool + Send + Sync> =
        Arc::new(|ip| ip.is_loopback());
    let server = tokio::spawn(tako_db::http::serve(
        home.host.clone(),
        listener,
        Access::Peers { allow },
    ));

    // The app's server only knows its binding and where the database lives.
    let edge = DatabaseHost::new(HostConfig::default());
    let token = generate_token();
    edge.set_bindings(
        "shop/production",
        vec![Binding {
            token_hash: hash_token(&token),
            database: home.id.clone(),
            home: Home::Remote {
                upstream,
                key: key.clone(),
            },
        }],
    );
    let request = |body: Value| {
        Request::post("/v3/pipeline")
            .header("authorization", format!("Bearer {token}"))
            .body(Full::new(Bytes::from(body.to_string())))
            .unwrap()
    };
    let (status, begin) = send(
        &edge,
        &Access::Apps,
        request(json!({"baton": null, "requests": [execute("CREATE TABLE t (x)"), execute("BEGIN"), execute("INSERT INTO t VALUES (1)")]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{begin}");
    assert!(begin["baton"].is_string());
    let (status, commit) = send(
        &edge,
        &Access::Apps,
        request(json!({"baton": begin["baton"], "requests": [execute("COMMIT"), execute("SELECT count(*) FROM t"), {"type": "close"}]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{commit}");
    assert_eq!(
        rows(&commit["results"][1]),
        &json!([[{"type": "integer", "value": "1"}]])
    );

    // A release command's temporary binding uses the environment's grant.
    let release_token = generate_token();
    edge.set_bindings(
        "shop/production#release",
        vec![Binding {
            token_hash: hash_token(&release_token),
            database: home.id.clone(),
            home: Home::Remote {
                upstream,
                key: key.clone(),
            },
        }],
    );
    let (status, release) = send(
        &edge,
        &Access::Apps,
        Request::post("/v3/pipeline")
            .header("authorization", format!("Bearer {release_token}"))
            .body(Full::new(Bytes::from(
                json!({"baton": null, "requests": [execute("SELECT count(*) FROM t")]}).to_string(),
            )))
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{release}");

    // The service's scope and key are independent of both the app and release.
    let replay_key = generate_token();
    let replay_scope = "shop/production#channels";
    home.host
        .set_remote_grants(replay_scope, BTreeSet::from([home.id.clone()]), &replay_key);
    // The workflow store's grant is separate from replay's too.
    let workflows_key = generate_token();
    let workflows_scope = "shop/production#workflows";
    home.host.set_remote_grants(
        workflows_scope,
        BTreeSet::from([home.id.clone()]),
        &workflows_key,
    );
    for (scope, peer_key, expected) in [
        (replay_scope, &replay_key, StatusCode::OK),
        (replay_scope, &key, StatusCode::FORBIDDEN),
        (workflows_scope, &workflows_key, StatusCode::OK),
        (workflows_scope, &replay_key, StatusCode::FORBIDDEN),
        (workflows_scope, &key, StatusCode::FORBIDDEN),
        (
            "shop/production#release",
            &replay_key,
            StatusCode::FORBIDDEN,
        ),
        (
            "shop/production#release#channels",
            &replay_key,
            StatusCode::FORBIDDEN,
        ),
    ] {
        let token = generate_token();
        edge.set_bindings(
            scope,
            vec![Binding {
                token_hash: hash_token(&token),
                database: home.id.clone(),
                home: Home::Remote {
                    upstream,
                    key: peer_key.clone(),
                },
            }],
        );
        let request = Request::post("/v3/pipeline")
            .header("authorization", format!("Bearer {token}"))
            .body(Full::new(Bytes::from(
                json!({"requests":[execute("SELECT 1")]}).to_string(),
            )))
            .unwrap();
        assert_eq!(send(&edge, &Access::Apps, request).await.0, expected);
    }

    // A forwarded request with another key is refused, so a process on a
    // granted server cannot act for the environment without its server.
    let forged = Request::post("/v3/pipeline")
        .header(SCOPE_HEADER, "shop/production")
        .header(DATABASE_HEADER, home.id.as_str())
        .header(KEY_HEADER, "not-the-key")
        .body(Full::new(Bytes::from(
            json!({"baton": null, "requests": [execute("SELECT 1")]}).to_string(),
        )))
        .unwrap();
    let allow_loopback: Arc<dyn Fn(std::net::IpAddr) -> bool + Send + Sync> =
        Arc::new(|ip| ip.is_loopback());
    let (status, _) = send(
        &home.host,
        &Access::Peers {
            allow: allow_loopback,
        },
        forged,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Without a grant the home server refuses forwarded requests.
    home.host
        .set_remote_grants("shop/production", BTreeSet::new(), &key);
    let (status, _) = send(
        &edge,
        &Access::Apps,
        request(json!({"baton": null, "requests": [execute("SELECT 1")]})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Peers that are not servers of the network are refused outright.
    let deny: Arc<dyn Fn(std::net::IpAddr) -> bool + Send + Sync> = Arc::new(|_| false);
    let forwarded = Request::post("/v3/pipeline")
        .header(SCOPE_HEADER, "shop/production")
        .header(DATABASE_HEADER, home.id.as_str())
        .body(Full::new(Bytes::from(
            json!({"baton": null, "requests": []}).to_string(),
        )))
        .unwrap();
    assert_eq!(
        send(&home.host, &Access::Peers { allow: deny }, forwarded)
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    server.abort();
}

#[tokio::test]
async fn unreachable_home_servers_return_bad_gateway() {
    let edge = DatabaseHost::new(HostConfig::default());
    let token = generate_token();
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let upstream = closed.local_addr().unwrap();
    drop(closed);
    edge.set_bindings(
        "shop/production",
        vec![Binding {
            token_hash: hash_token(&token),
            database: DatabaseId::generate(),
            home: Home::Remote {
                upstream,
                key: generate_token(),
            },
        }],
    );
    let request = Request::post("/v3/pipeline")
        .header("authorization", format!("Bearer {token}"))
        .body(Full::new(Bytes::from(
            json!({"baton": null, "requests": []}).to_string(),
        )))
        .unwrap();
    assert_eq!(
        send(&edge, &Access::Apps, request).await.0,
        StatusCode::BAD_GATEWAY
    );
}
