//! Axum adapter for typed private network handlers.
//!
//! Tako sends `POST /network` to the internal host. `/_tako/network` is the
//! server-to-server transport and never reaches an application.

use crate::handler::{HandlerError, Registry};
use ::axum::Json;
use ::axum::body::{Body, to_bytes};
use ::axum::extract::State;
use ::axum::http::header::{CONTENT_TYPE, HeaderValue};
use ::axum::http::{Method, Request, StatusCode};
use ::axum::middleware::Next;
use ::axum::response::{IntoResponse, Response};
use serde::Serialize;
use serde_json::{Value, json};
use std::io::{self, Write};
use std::sync::Arc;

const NETWORK_PATH: &str = "/network";
const LIMIT: usize = 1024 * 1024;

#[derive(Serialize)]
struct Success<'a> {
    status: &'static str,
    data: &'a Value,
}

/// A writer that fails before allocating a response larger than the protocol
/// bound. The success envelope is serialized directly into it.
struct LimitedWriter {
    bytes: Vec<u8>,
    limit: usize,
}

impl LimitedWriter {
    fn new(limit: usize) -> Self {
        Self {
            bytes: Vec::new(),
            limit,
        }
    }

    fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }
}

impl Write for LimitedWriter {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        let Some(length) = self.bytes.len().checked_add(buffer.len()) else {
            return Err(io::Error::other("network response too large"));
        };
        if length > self.limit {
            return Err(io::Error::other("network response too large"));
        }
        self.bytes.extend_from_slice(buffer);
        Ok(buffer.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn is_network_request(request: &Request<Body>) -> bool {
    request.uri().path() == NETWORK_PATH
        && request
            .headers()
            .get("host")
            .and_then(|host| host.to_str().ok())
            .is_some_and(crate::is_internal_host)
}

pub(crate) async fn network_middleware(
    State(registry): State<Arc<Registry>>,
    request: Request<Body>,
    next: Next,
) -> Response {
    if !is_network_request(&request) {
        return next.run(request).await;
    }
    handle_network(request, &registry, crate::internal_token()).await
}

fn response(status: StatusCode, body: Value, token: Option<&str>) -> Response {
    let mut response = (status, Json(body)).into_response();
    response
        .headers_mut()
        .insert("cache-control", "no-store".parse().unwrap());
    if let Some(token) = token.and_then(|token| token.parse().ok()) {
        response
            .headers_mut()
            .insert(crate::INTERNAL_TOKEN_HEADER, token);
    }
    response
}

fn response_bytes(status: StatusCode, bytes: Vec<u8>, token: Option<&str>) -> Response {
    let mut response = Response::new(Body::from(bytes));
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    response
        .headers_mut()
        .insert("cache-control", "no-store".parse().unwrap());
    if let Some(token) = token.and_then(|token| token.parse().ok()) {
        response
            .headers_mut()
            .insert(crate::INTERNAL_TOKEN_HEADER, token);
    }
    response
}

fn reject(message: &'static str, code: Option<&'static str>) -> Value {
    let mut body = serde_json::Map::new();
    body.insert("status".into(), json!("error"));
    body.insert("message".into(), json!(message));
    if let Some(code) = code {
        body.insert("code".into(), json!(code));
    }
    Value::Object(body)
}

async fn handle_network(
    request: Request<Body>,
    registry: &Registry,
    token: Option<&str>,
) -> Response {
    let provided = request
        .headers()
        .get(crate::INTERNAL_TOKEN_HEADER)
        .and_then(|value| value.to_str().ok());
    if !token.is_some_and(|token| Some(token) == provided) {
        return response(StatusCode::FORBIDDEN, json!({"error": "Forbidden"}), None);
    }
    if request.method() != Method::POST {
        return response(
            StatusCode::METHOD_NOT_ALLOWED,
            reject("Method not allowed", Some("invalid_request")),
            token,
        );
    }
    let body = match to_bytes(request.into_body(), LIMIT).await {
        Ok(body) => body,
        Err(_) => {
            return response(
                StatusCode::PAYLOAD_TOO_LARGE,
                reject("Network request too large", Some("invalid_request")),
                token,
            );
        }
    };
    let invocation: Value = match serde_json::from_slice(&body) {
        Ok(invocation) => invocation,
        Err(_) => {
            return response(
                StatusCode::BAD_REQUEST,
                reject("Invalid network invocation", Some("invalid_request")),
                token,
            );
        }
    };
    let name = invocation
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| crate::handler::valid_primitive_name(name));
    let request = invocation.get("request");
    let Some((name, request)) = name.zip(request) else {
        return response(
            StatusCode::BAD_REQUEST,
            reject("Invalid network invocation", Some("invalid_request")),
            token,
        );
    };
    if request.get("operation").and_then(Value::as_str) != Some("call") {
        return response(
            StatusCode::BAD_REQUEST,
            reject("Unsupported network operation", Some("invalid_request")),
            token,
        );
    }
    let Some(handler) = registry.get(name) else {
        return response(
            StatusCode::NOT_FOUND,
            reject("Unknown network handler", None),
            token,
        );
    };
    let input = request.get("input").cloned().unwrap_or(Value::Null);
    match handler.invoke(input).await {
        Ok(data) => {
            let mut body = LimitedWriter::new(LIMIT);
            if serde_json::to_writer(
                &mut body,
                &Success {
                    status: "ok",
                    data: &data,
                },
            )
            .is_err()
            {
                return response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    reject("Network invocation failed", None),
                    token,
                );
            }
            response_bytes(StatusCode::OK, body.into_bytes(), token)
        }
        Err(HandlerError::InvalidInput) => response(
            StatusCode::BAD_REQUEST,
            reject("Invalid network input", Some("invalid_request")),
            token,
        ),
        Err(HandlerError::Application) => response(
            StatusCode::INTERNAL_SERVER_ERROR,
            reject("Network invocation failed", None),
            token,
        ),
    }
}

#[cfg(test)]
mod tests;
