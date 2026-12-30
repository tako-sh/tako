//! Control operations never invoke a shell or expose environment values on argv.
use crate::{
    protocol::{self, Reply, Request},
    run_dir,
};
use serde_json::Value;
use std::{path::Path, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, DuplexStream},
    net::UnixStream,
};

fn error(e: std::io::Error) -> String {
    format!("Tako runtime: {e}")
}

async fn connect(request: &Request) -> Result<UnixStream, String> {
    let mut socket = UnixStream::connect(run_dir().join("control.sock"))
        .await
        .map_err(error)?;
    protocol::check_peer(&socket).map_err(error)?;
    protocol::send(&mut socket, request).await.map_err(error)?;
    Ok(socket)
}

async fn call<T: serde::de::DeserializeOwned>(request: Request) -> Result<T, String> {
    let timeout = match &request {
        Request::Wait(_) => None,
        Request::Exec(_, _, _, secs) => Some(secs.saturating_add(45)),
        Request::Pull(..) => Some(1800),
        Request::Import(..) | Request::Gc(..) | Request::GcInstalls(..) => Some(600),
        Request::Stop(_, grace) => Some(grace.saturating_add(30)),
        Request::CheckRuntimeWithTcp | Request::ProbeTcp { .. } => Some(5),
        _ => Some(60),
    };
    let operation = async {
        let mut socket = connect(&request).await?;
        let response = protocol::receive::<Reply>(&mut socket)
            .await
            .map_err(error)??;
        serde_json::from_value(response).map_err(|_| "Unexpected runtime reply".into())
    };
    if let Some(secs) = timeout {
        tokio::time::timeout(Duration::from_secs(secs), operation)
            .await
            .map_err(|_| "Tako runtime timed out")?
    } else {
        operation.await
    }
}

pub async fn check_runtime() -> Result<(), String> {
    runtime_backend().await.map(|_| ())
}

pub async fn runtime_backend() -> Result<String, String> {
    let backend: String = call(Request::CheckRuntimeWithTcp).await?;
    match backend.as_str() {
        "tako-run" => Ok(backend),
        _ => Err("Unknown runtime backend".into()),
    }
}
pub async fn create(service: crate::service::Service) -> Result<String, String> {
    call(Request::Create(Box::new(service))).await
}
pub async fn start(id: &str) -> Result<(), String> {
    call(Request::Start(id.into())).await
}
pub async fn wait(id: &str) -> Result<i32, String> {
    // A runtime restart drops outstanding sockets. Reconnect only the
    // read-only observer, never replay a lifecycle mutation or a hook.
    let mut backoff = Duration::from_millis(25);
    let mut first_failure = None;
    loop {
        let result = call(Request::Wait(id.into())).await;
        let Err(ref message) = result else {
            return result;
        };
        if !message.starts_with("Tako runtime: ")
            || first_failure
                .get_or_insert_with(tokio::time::Instant::now)
                .elapsed()
                >= Duration::from_secs(60)
        {
            return result;
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(Duration::from_secs(1));
    }
}
pub async fn terminate(id: &str) -> Result<(), String> {
    call(Request::Terminate(id.into())).await
}
pub async fn stop(id: &str, grace: u64) -> Result<(), String> {
    call(Request::Stop(id.into(), grace)).await
}
pub async fn remove(id: &str) -> Result<(), String> {
    call(Request::Remove(id.into())).await
}
pub async fn inspect(id: &str) -> Result<Value, String> {
    call(Request::Inspect(id.into())).await
}
/// Ask the runtime to connect to the container behind a published listener.
pub async fn probe_tcp(id: &str, host_port: u16) -> Result<bool, String> {
    call(Request::ProbeTcp {
        id: id.into(),
        host_port,
    })
    .await
}

pub async fn list(labels: &[String]) -> Result<Vec<Value>, String> {
    call(Request::List(labels.to_vec())).await
}
pub async fn inspect_image(reference: &str) -> Result<Value, String> {
    call(Request::Image(reference.into())).await
}
pub async fn pull(reference: &str, platform: Option<&str>) -> Result<String, String> {
    call(Request::Pull(reference.into(), platform.map(Into::into))).await
}
pub async fn image_tag(source: &str, alias: &str) -> Result<(), String> {
    call(Request::Tag(source.into(), alias.into())).await
}
pub async fn import_archive(path: &Path, id: &str) -> Result<String, String> {
    call(Request::Import(
        path.canonicalize().map_err(error)?,
        id.into(),
    ))
    .await
}
pub async fn remove_image(reference: &str) -> Result<(), String> {
    call(Request::Evict(reference.into())).await
}
pub async fn gc(pins: &[String]) -> Result<(), String> {
    call(Request::Gc(pins.to_vec())).await
}
/// Publish a successful job's writes as a read-only layer keyed by its task ID.
pub async fn commit_install(id: &str) -> Result<(), String> {
    call(Request::CommitInstall(id.into())).await
}
pub async fn has_install(key: &str, image: &str, scope: &str) -> Result<bool, String> {
    call(Request::HasInstall {
        key: key.into(),
        image: image.into(),
        scope: scope.into(),
    })
    .await
}
pub async fn gc_installs(pins: &[String]) -> Result<(), String> {
    call(Request::GcInstalls(pins.to_vec())).await
}
pub async fn exec(id: &str, args: &[String], input: Vec<u8>) -> Result<Value, String> {
    exec_with_timeout(id, args, input, 15).await
}

pub async fn exec_with_timeout(
    id: &str,
    args: &[String],
    input: Vec<u8>,
    seconds: u64,
) -> Result<Value, String> {
    call(Request::Exec(id.into(), args.to_vec(), input, seconds)).await
}

pub async fn copy_assets(image: &str, source: &str) -> Result<std::fs::File, String> {
    let mut socket = connect(&Request::Assets(image.into(), source.into())).await?;
    let reply = protocol::receive::<Reply>(&mut socket)
        .await
        .map_err(error)??;
    let size = reply
        .as_u64()
        .filter(|n| *n <= 1 << 30)
        .ok_or("Invalid public asset size")?;
    let mut file = tokio::fs::File::from_std(tempfile::tempfile().map_err(error)?);
    if tokio::io::copy(&mut socket.take(size), &mut file)
        .await
        .map_err(error)?
        != size
    {
        return Err("Truncated public asset archive".into());
    }
    file.flush().await.map_err(error)?;
    Ok(file.into_std().await)
}

pub(crate) mod logs;

pub async fn log_stream(id: &str, stderr: bool, follow: bool) -> Result<DuplexStream, String> {
    if id.len() != 64
        || !id
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        return Err("Invalid task ID".into());
    }
    let path = crate::data_dir().join("logs").join(id).join(if stderr {
        "stderr.log"
    } else {
        "stdout.log"
    });
    logs::stream(&path, follow).await.map_err(error)
}
