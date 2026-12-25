use std::convert::Infallible;

use bytes::Bytes;
use http::{
    Request, StatusCode,
    header::{CACHE_CONTROL, CONTENT_TYPE, HOST},
};
use http_body_util::{BodyExt, Full};
use tako::{
    INTERNAL_TOKEN_HEADER, Registry,
    internal_http::{Dispatch, dispatch},
};

#[tako::handler("echo")]
async fn echo(input: String) -> Result<String, Infallible> {
    Ok(input)
}

#[tokio::test]
async fn dispatch_uses_the_runtime_bootstrap() {
    // Bootstrap is consumed and cached process-wide. Supply it just as a
    // container launch does, without mutating the test runner's environment.
    if std::env::var_os("TAKO_DISPATCH_TEST_CHILD").is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "dispatch_uses_the_runtime_bootstrap"])
            .env("TAKO_DISPATCH_TEST_CHILD", "1")
            .env(
                tako::BOOTSTRAP_DATA_ENV,
                r#"{"token":"secret","secretNames":[]}"#,
            )
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }

    let handlers = Registry::new([echo_handler()]).unwrap();
    let invocation = r#"{"name":"echo","request":{"operation":"call","input":"hello"}}"#;
    for (path, method, token, status, expected) in [
        (
            "/status",
            "GET",
            "secret",
            StatusCode::OK,
            tako::status_body(),
        ),
        (
            "/status",
            "POST",
            "secret",
            StatusCode::OK,
            tako::status_body(),
        ),
        (
            "/status",
            "GET",
            "wrong",
            StatusCode::FORBIDDEN,
            serde_json::json!({"error":"Forbidden"}),
        ),
        (
            "/network",
            "POST",
            "secret",
            StatusCode::OK,
            serde_json::json!({"status":"ok","data":"hello"}),
        ),
        (
            "/network",
            "GET",
            "wrong",
            StatusCode::FORBIDDEN,
            serde_json::json!({"error":"Forbidden"}),
        ),
        (
            "/network",
            "GET",
            "secret",
            StatusCode::METHOD_NOT_ALLOWED,
            serde_json::json!({"status":"error","message":"Method not allowed","code":"invalid_request"}),
        ),
    ] {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header(HOST, "app.tako:3000")
            .header(INTERNAL_TOKEN_HEADER, token)
            .body(Full::new(Bytes::from_static(invocation.as_bytes())))
            .unwrap();
        let registry = (path == "/network").then_some(&handlers);
        let Dispatch::Handled(response) = dispatch(request, registry).await else {
            panic!("passed through {method} {path}");
        };
        assert_eq!(response.status(), status);
        let forbidden = status == StatusCode::FORBIDDEN;
        assert_eq!(
            response
                .headers()
                .get(INTERNAL_TOKEN_HEADER)
                .map(|h| h.to_str().unwrap()),
            (!forbidden).then_some("secret")
        );
        let content_type = if forbidden && path == "/status" {
            "text/plain; charset=utf-8"
        } else {
            "application/json"
        };
        assert_eq!(response.headers()[CONTENT_TYPE], content_type);
        assert_eq!(
            response
                .headers()
                .get(CACHE_CONTROL)
                .map(|h| h.to_str().unwrap()),
            (path == "/network").then_some("no-store")
        );
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
            expected
        );
    }
}
