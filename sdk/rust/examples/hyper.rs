use std::{convert::Infallible, io, sync::Arc};

use bytes::Bytes;
use http::{Request, Response};
use http_body_util::Full;
use hyper::{body::Incoming, server::conn::http1, service::service_fn};
use hyper_util::{rt::TokioIo, server::graceful::GracefulShutdown};
use tako::{
    Registry,
    internal_http::{Dispatch, dispatch},
};

#[tako::handler("echo")]
async fn echo(input: String) -> Result<String, Infallible> {
    Ok(input)
}

async fn serve(
    request: Request<Incoming>,
    handlers: Arc<Registry>,
) -> Result<Response<Full<Bytes>>, Infallible> {
    Ok(match dispatch(request, Some(&handlers)).await {
        Dispatch::Handled(response) => response,
        Dispatch::PassThrough(request) => {
            let message = format!("Application route: {}\n", request.uri().path());
            Response::new(Full::new(Bytes::from(message)))
        }
    })
}

#[tokio::main]
async fn main() -> io::Result<()> {
    let handlers = Arc::new(Registry::new([echo_handler()]).map_err(io::Error::other)?);
    #[cfg(unix)]
    let shutdown = {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate())?;
        let mut interrupt = signal(SignalKind::interrupt())?;
        async move {
            tokio::select! { _ = term.recv() => {}, _ = interrupt.recv() => {} }
        }
    };
    #[cfg(not(unix))]
    let shutdown = tokio::signal::ctrl_c();
    tokio::pin!(shutdown);

    // Tako binds HOST:PORT and reports the chosen port on the readiness pipe.
    let listener = tako::listener().await?;
    eprintln!("Listening on {}", listener.local_addr()?);
    let graceful = GracefulShutdown::new();
    loop {
        let (stream, _) = tokio::select! {
            _ = &mut shutdown => break,
            stream = listener.accept() => stream?,
        };
        let handlers = handlers.clone();
        let service = service_fn(move |request| serve(request, handlers.clone()));
        let connection = http1::Builder::new().serve_connection(TokioIo::new(stream), service);
        let watcher = graceful.watcher();
        tokio::spawn(async move {
            if let Err(error) = watcher.watch(connection).await {
                eprintln!("HTTP connection failed: {error}");
            }
        });
    }
    drop(listener);
    graceful.shutdown().await;
    Ok(())
}
