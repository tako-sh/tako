//! Serve Tako's internal HTTP endpoints from an application-owned server.

use crate::handler::{HandlerError, Registry};
use bytes::Bytes;
use http::header::{CACHE_CONTROL, CONTENT_TYPE, HOST, HeaderValue};
use http::{Method, Request, Response, StatusCode};
use http_body::Body;
use http_body_util::{BodyExt, Full, Limited};
use serde_json::{Value, json};
use std::io::{self, Write};

type ResponseBody = Full<Bytes>;

/// The outcome of offering a request to Tako before application routing.
pub enum Dispatch<B> {
    /// Send this response to the caller.
    Handled(Response<Full<Bytes>>),
    /// Continue routing the original request, including its body and extensions.
    PassThrough(Request<B>),
}

/// Handle internal `/status` probes and, with a handler registry, `/network`
/// calls. Only the single-label internal host in the Host header is eligible.
/// All other requests pass through without polling the body.
pub async fn dispatch<B: Body>(request: Request<B>, registry: Option<&Registry>) -> Dispatch<B> {
    let host = request
        .headers()
        .get(HOST)
        .and_then(|host| host.to_str().ok());
    if !host.is_some_and(crate::is_internal_host) {
        return Dispatch::PassThrough(request);
    }
    let response = match (request.uri().path(), registry) {
        ("/status", _) => handle_status(&request, crate::internal_token()),
        ("/network", Some(registry)) => {
            handle_network(request, registry, crate::internal_token()).await
        }
        _ => return Dispatch::PassThrough(request),
    };
    Dispatch::Handled(response)
}

const LIMIT: usize = 1024 * 1024;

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

fn authenticated<B>(request: &Request<B>, token: Option<&str>) -> bool {
    let provided = request
        .headers()
        .get(crate::INTERNAL_TOKEN_HEADER)
        .and_then(|value| value.to_str().ok());
    crate::token_matches(token, provided)
}

fn http_response(
    status: StatusCode,
    content_type: &'static str,
    bytes: impl Into<Bytes>,
    token: Option<&str>,
) -> Response<ResponseBody> {
    let mut response = Response::new(Full::new(bytes.into()));
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
    if let Some(token) = token.and_then(|token| HeaderValue::from_str(token).ok()) {
        response
            .headers_mut()
            .insert(crate::INTERNAL_TOKEN_HEADER, token);
    }
    response
}

fn handle_status<B>(request: &Request<B>, token: Option<&str>) -> Response<ResponseBody> {
    if authenticated(request, token) {
        http_response(
            StatusCode::OK,
            "application/json",
            crate::status_body().to_string(),
            token,
        )
    } else {
        http_response(
            StatusCode::FORBIDDEN,
            "text/plain; charset=utf-8",
            r#"{"error":"Forbidden"}"#,
            None,
        )
    }
}

fn response(status: StatusCode, body: Value, token: Option<&str>) -> Response<ResponseBody> {
    response_bytes(status, body.to_string(), token)
}

fn response_bytes(
    status: StatusCode,
    bytes: impl Into<Bytes>,
    token: Option<&str>,
) -> Response<ResponseBody> {
    let mut response = http_response(status, "application/json", bytes, token);
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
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

async fn handle_network<B: Body>(
    request: Request<B>,
    registry: &Registry,
    token: Option<&str>,
) -> Response<ResponseBody> {
    if !authenticated(&request, token) {
        return response(StatusCode::FORBIDDEN, json!({"error": "Forbidden"}), None);
    }
    if request.method() != Method::POST {
        return response(
            StatusCode::METHOD_NOT_ALLOWED,
            reject("Method not allowed", Some("invalid_request")),
            token,
        );
    }
    let limited = Limited::new(
        request.into_body().map_err(|_| "network body read failed"),
        LIMIT,
    );
    let body = match limited.collect().await {
        Ok(body) => body.to_bytes(),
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
            if body.write_all(br#"{"status":"ok","data":"#).is_err()
                || data.write_to(&mut body).is_err()
                || body.write_all(b"}").is_err()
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
