use super::*;
use crate::unix::AcceptBackoff;
use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper::{Method, Request, Response, StatusCode, body::Incoming, service::service_fn};
use hyper_util::rt::TokioIo;
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use std::{convert::Infallible, path::PathBuf, sync::Arc, time::Duration};
use tako_network::{MAX_BOOTSTRAP_BYTES, pairing::PATH};
use tokio::{
    net::TcpListener,
    sync::Semaphore,
    task::JoinSet,
    time::{sleep, timeout},
};
use tokio_rustls::TlsAcceptor;

pub(super) async fn serve(path: &Path, identity: Identity, port: u16) -> Result<()> {
    let config = rustls::ServerConfig::builder_with_provider(tako_network::tls::provider()?.into())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from(identity.certificate)],
            PrivatePkcs8KeyDer::from(identity.key.to_vec()).into(),
        )?;
    let tls = TlsAcceptor::from(Arc::new(config));
    let listener = if std::env::var_os("LISTEN_FDS").is_some() {
        use std::os::fd::FromRawFd;
        crate::activation::verify_activation(1)?;
        // SAFETY: tako-pairing.socket passes one listening TCP socket.
        let listener = unsafe { std::net::TcpListener::from_raw_fd(3) };
        if listener.local_addr()?.port() != port {
            return Err(std::io::Error::other("pairing activation port mismatch").into());
        }
        listener.set_nonblocking(true)?;
        TcpListener::from_std(listener)?
    } else {
        match tokio::net::TcpSocket::new_v6() {
            Ok(socket) => {
                socket2::SockRef::from(&socket).set_only_v6(false)?;
                socket.set_reuseaddr(true)?;
                socket.bind(([0u16; 8], port).into())?;
                socket.listen(128)?
            }
            Err(e) if e.raw_os_error() == Some(libc::EAFNOSUPPORT) => {
                TcpListener::bind(("0.0.0.0", port)).await?
            }
            Err(error) => return Err(error.into()),
        }
    };
    let capacity = Arc::new(Semaphore::new(16));
    let mut tasks = JoinSet::new();
    let directory = Directory::open(path, false)?;
    let mut accept_backoff = AcceptBackoff::new();
    let result: Result<()> = loop {
        match directory.exists(NODE_CONFIG_FILE) {
            Ok(true) => break Ok(()),
            Ok(false) => {}
            Err(error) => break Err(error.into()),
        }
        tokio::select! {
            conn = listener.accept(), if !accept_backoff.waiting() => {
                let (stream, _) = match conn {
                    Ok(accepted) => {
                        accept_backoff.reset();
                        accepted
                    }
                    Err(error) => {
                        if let Some(delay) = accept_backoff.record_error(&error) {
                            tracing::warn!(
                                %error,
                                failures = accept_backoff.failures(),
                                ?delay,
                                "Pairing listener accept failed; backing off"
                            );
                            continue;
                        }
                        tracing::error!(%error, "Pairing listener accept failed permanently");
                        break Err(error.into());
                    }
                };
                let Ok(permit) = capacity.clone().try_acquire_owned() else { continue; };
                let tls = tls.clone();
                let path = path.to_owned();
                tasks.spawn(async move {
                    let _permit = permit;
                    let _ = timeout(Duration::from_secs(30), async {
                        let stream = tls.accept(stream).await?;
                        hyper::server::conn::http1::Builder::new().keep_alive(false).max_buf_size(8192)
                            .serve_connection(TokioIo::new(stream), service_fn(move |req| respond(path.clone(), req))).await
                            .map_err(std::io::Error::other)
                    }).await;
                });
            }
            _ = tasks.join_next(), if !tasks.is_empty() => (),
            _ = tokio::time::sleep_until(accept_backoff.deadline()), if accept_backoff.waiting() => accept_backoff.expired(),
            _ = sleep(Duration::from_millis(150)) => (),
        }
    };
    // Release the port even if the committing request's reply is lost.
    drop(listener);
    let _ = timeout(Duration::from_secs(2), async {
        while tasks.join_next().await.is_some() {}
    })
    .await;
    result
}

async fn respond(
    path: PathBuf,
    req: Request<Incoming>,
) -> std::result::Result<Response<Full<Bytes>>, Infallible> {
    let empty = |status| {
        Response::builder()
            .status(status)
            .body(Full::new(Bytes::new()))
            .unwrap()
    };
    if req.uri().path_and_query().map(|p| p.as_str()) != Some(PATH) {
        return Ok(empty(StatusCode::NOT_FOUND));
    }
    if req.method() == Method::GET {
        return Ok(empty(StatusCode::NO_CONTENT));
    }
    if req.method() != Method::POST {
        return Ok(empty(StatusCode::METHOD_NOT_ALLOWED));
    }
    let Ok(body) = Limited::new(req.into_body(), MAX_BOOTSTRAP_BYTES)
        .collect()
        .await
    else {
        return Ok(empty(StatusCode::PAYLOAD_TOO_LARGE));
    };
    let result = tokio::task::spawn_blocking(move || {
        let request =
            serde_json::from_slice(&body.to_bytes()).map_err(|_| StatusCode::BAD_REQUEST)?;
        let response = handle(
            &path,
            request,
            now().map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?,
            |request, reserve_claim| crate::network_bootstrap::local(&path, request, reserve_claim),
        )?;
        let bytes = serde_json::to_vec(&response).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        if bytes.len() > MAX_BOOTSTRAP_BYTES {
            return Err(StatusCode::INTERNAL_SERVER_ERROR);
        }
        Ok(bytes)
    })
    .await;
    Ok(match result {
        Ok(Ok(bytes)) => Response::builder()
            .header("Content-Type", "application/json")
            .body(Full::new(Bytes::from(bytes)))
            .unwrap(),
        Ok(Err(status)) => empty(status),
        Err(_) => empty(StatusCode::INTERNAL_SERVER_ERROR),
    })
}
