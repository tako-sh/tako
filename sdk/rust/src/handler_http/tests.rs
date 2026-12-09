use super::*;
use crate::handler::Registry;
use ::axum::body::to_bytes;
use ::axum::http::Request;
use serde::Deserialize;
use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
struct LookupInput {
    #[serde(rename = "user_id")]
    id: String,
}

#[derive(serde::Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
struct LookupOutput {
    #[serde(rename = "display_name")]
    name: String,
}

#[derive(Debug)]
struct AppError;

static LOOKUP_CALLS: AtomicUsize = AtomicUsize::new(0);
static FAIL_CALLS: AtomicUsize = AtomicUsize::new(0);
static LARGE_CALLS: AtomicUsize = AtomicUsize::new(0);

#[tako::handler("lookup")]
async fn lookup(input: LookupInput) -> Result<LookupOutput, AppError> {
    LOOKUP_CALLS.fetch_add(1, Ordering::SeqCst);
    Ok(LookupOutput {
        name: format!("user:{}", input.id),
    })
}

#[tako::handler("fail")]
async fn fail(_input: LookupInput) -> Result<LookupOutput, AppError> {
    FAIL_CALLS.fetch_add(1, Ordering::SeqCst);
    Err(AppError)
}

#[tako::handler("large")]
async fn large(_input: LookupInput) -> Result<String, AppError> {
    LARGE_CALLS.fetch_add(1, Ordering::SeqCst);
    Ok("x".repeat(LIMIT))
}

#[tako::handler("never")]
async fn never(_input: LookupInput) -> Result<LookupOutput, AppError> {
    panic!("rejected request invoked user code")
}

fn registry() -> Registry {
    Registry::new([
        lookup_handler(),
        fail_handler(),
        large_handler(),
        never_handler(),
    ])
    .unwrap()
}

fn request(path: &str, method: &str, token: Option<&str>, body: Value) -> Request<Body> {
    let mut builder = Request::builder()
        .uri(path)
        .method(method)
        .header("host", "app.tako");
    if let Some(token) = token {
        builder = builder.header(crate::INTERNAL_TOKEN_HEADER, token);
    }
    builder.body(Body::from(body.to_string())).unwrap()
}

async fn json_body(response: Response) -> Value {
    serde_json::from_slice(&to_bytes(response.into_body(), LIMIT).await.unwrap()).unwrap()
}

fn invocation(name: &str, body: Value) -> Value {
    json!({"name": name, "request": {"operation": "call", "input": body}})
}

#[tokio::test]
async fn unauthorized_requests_never_invoke_user_code() {
    let registry = registry();
    for token in [None, Some("wrong")] {
        let response = handle_network(
            request(
                NETWORK_PATH,
                "POST",
                token,
                invocation("never", json!({"user_id": "u1"})),
            ),
            &registry,
            Some("secret"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert!(
            !response
                .headers()
                .contains_key(crate::INTERNAL_TOKEN_HEADER)
        );
        assert_eq!(json_body(response).await, json!({"error": "Forbidden"}));
    }
}

#[tokio::test]
async fn call_dispatches_once_with_renamed_wire_fields() {
    let registry = registry();
    LOOKUP_CALLS.store(0, Ordering::SeqCst);
    let response = handle_network(
        request(
            NETWORK_PATH,
            "POST",
            Some("secret"),
            invocation("lookup", json!({"user_id": "u1"})),
        ),
        &registry,
        Some("secret"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[crate::INTERNAL_TOKEN_HEADER], "secret");
    assert_eq!(
        json_body(response).await,
        json!({"status": "ok", "data": {"display_name": "user:u1"}})
    );
    assert_eq!(LOOKUP_CALLS.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn malformed_unknown_and_unauthenticated_requests_do_not_invoke() {
    let registry = registry();
    for body in [
        json!({"name": "never", "request": {"operation": "call", "input": {"id": "u1"}}}),
        json!({"name": "missing", "request": {"operation": "call", "input": {"user_id": "u1"}}}),
        json!({"name": "never", "request": {"operation": "publish"}}),
        json!({"name": "app.lookup", "request": {"operation": "call", "input": {}}}),
        json!({"request": {"operation": "call", "input": {}}}),
    ] {
        let response = handle_network(
            request(NETWORK_PATH, "POST", Some("secret"), body),
            &registry,
            Some("secret"),
        )
        .await;
        assert!(
            matches!(
                response.status(),
                StatusCode::BAD_REQUEST | StatusCode::NOT_FOUND
            ),
            "{}",
            response.status()
        );
    }
    let response = handle_network(
        request(
            NETWORK_PATH,
            "GET",
            Some("secret"),
            invocation("never", json!({"user_id": "u1"})),
        ),
        &registry,
        Some("secret"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(json_body(response).await["code"], "invalid_request");
}

#[tokio::test]
async fn invalid_input_is_reported_before_user_code_and_errors_stay_private() {
    let registry = registry();
    FAIL_CALLS.store(0, Ordering::SeqCst);
    let response = handle_network(
        request(
            NETWORK_PATH,
            "POST",
            Some("secret"),
            invocation("never", json!({"user_id": 7})),
        ),
        &registry,
        Some("secret"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(json_body(response).await["code"], "invalid_request");

    let response = handle_network(
        request(
            NETWORK_PATH,
            "POST",
            Some("secret"),
            invocation("fail", json!({"user_id": "u1"})),
        ),
        &registry,
        Some("secret"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = json_body(response).await;
    assert_eq!(
        body,
        json!({"status": "error", "message": "Network invocation failed"})
    );
    assert!(!body.to_string().contains("AppError"));
    assert_eq!(FAIL_CALLS.load(Ordering::SeqCst), 1);
}

#[test]
fn response_serialization_stops_at_the_limit() {
    let mut body = LimitedWriter::new(4);
    assert!(body.write_all(b"12345").is_err());
}

#[tokio::test]
async fn request_and_response_limits_are_enforced() {
    let registry = registry();
    LARGE_CALLS.store(0, Ordering::SeqCst);
    let oversized = json!({"name": "never", "request": {"operation": "call", "input": {"user_id": "u".repeat(LIMIT)}}});
    let response = handle_network(
        request(NETWORK_PATH, "POST", Some("secret"), oversized),
        &registry,
        Some("secret"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);

    let response = handle_network(
        request(
            NETWORK_PATH,
            "POST",
            Some("secret"),
            invocation("large", json!({"user_id": "u1"})),
        ),
        &registry,
        Some("secret"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(LARGE_CALLS.load(Ordering::SeqCst), 1);
}

#[test]
fn only_the_internal_host_and_network_path_are_dispatched() {
    assert!(is_network_request(&request(
        NETWORK_PATH,
        "POST",
        None,
        Value::Null
    )));
    assert!(!is_network_request(&request(
        "/",
        "POST",
        None,
        Value::Null
    )));
    let mut external = request(NETWORK_PATH, "POST", None, Value::Null);
    *external.headers_mut().get_mut("host").unwrap() = "example.com".parse().unwrap();
    assert!(!is_network_request(&external));
}

#[tokio::test]
async fn composes_with_presence_and_stores_adapters() {
    use ::axum::routing::get;
    use ::tower::ServiceExt;

    let app = crate::axum::router_with_handlers(
        crate::axum::router_with_realtime(
            ::axum::Router::new().route("/", get(|| async { "app" })),
            Arc::new(crate::PresenceRegistry::new()),
            Arc::new(crate::StoreRegistry::new()),
        ),
        Arc::new(registry()),
    );
    let request = Request::builder()
        .uri("/")
        .method("GET")
        .header("host", "example.com")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn an_application_owned_public_network_route_is_left_alone() {
    use ::axum::routing::post;
    use ::tower::ServiceExt;

    let app = crate::axum::router_with_handlers(
        ::axum::Router::new().route("/network", post(|| async { "app-owned" })),
        Arc::new(registry()),
    );
    let mut request = Request::builder()
        .uri(NETWORK_PATH)
        .method("POST")
        .header("host", "example.com")
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), LIMIT).await.unwrap();
    assert_eq!(&body[..], b"app-owned");

    request = Request::builder()
        .uri("/")
        .method("GET")
        .header("host", "app.tako")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}
