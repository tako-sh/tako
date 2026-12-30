//! Single request per connection. Control messages carry secrets and are never logged.
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{io, path::PathBuf};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
};

#[derive(Deserialize, Serialize)]
pub(crate) enum Request {
    // Require a controller that can check readiness inside the task network.
    CheckRuntimeWithTcp,
    Create(Box<crate::service::Service>),
    Start(String),
    Wait(String),
    Stop(String, u64),
    Terminate(String),
    Remove(String),
    Inspect(String),
    ProbeTcp {
        id: String,
        host_port: u16,
    },
    List(Vec<String>),
    Import(PathBuf, String),
    Pull(String, Option<String>),
    Tag(String, String),
    Image(String),
    Evict(String),
    Gc(Vec<String>),
    CommitInstall(String),
    HasInstall {
        key: String,
        image: String,
        scope: String,
    },
    GcInstalls(Vec<String>),
    Assets(String, String),
    Exec(String, Vec<String>, Vec<u8>, u64),
}

pub(crate) type Reply = Result<serde_json::Value, String>;
const LIMIT: usize = 16 * 1024 * 1024;

pub(crate) async fn send(stream: &mut UnixStream, msg: &impl Serialize) -> io::Result<()> {
    let bytes = serde_json::to_vec(msg)?;
    if bytes.len() > LIMIT {
        return Err(io::Error::other("Runtime control message too large"));
    }
    stream.write_u32(bytes.len() as u32).await?;
    stream.write_all(&bytes).await
}
pub(crate) async fn receive<T: DeserializeOwned>(stream: &mut UnixStream) -> io::Result<T> {
    let size = stream.read_u32().await? as usize;
    if size > LIMIT {
        return Err(io::Error::other("Runtime control message too large"));
    }
    let mut bytes = vec![0; size];
    stream.read_exact(&mut bytes).await?;
    serde_json::from_slice(&bytes).map_err(|_| io::Error::other("Invalid runtime message"))
}

pub(crate) fn check_peer(stream: &UnixStream) -> io::Result<()> {
    // SO_PEERCRED is translated into the receiving user namespace.
    if stream.peer_cred()?.uid() != unsafe { libc::geteuid() } {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Unexpected runtime peer",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn create_preserves_literal_arguments_and_separates_secret_payloads() {
        let mut service = crate::service::Service::new("image", Some("app"));
        service.program.command = vec![
            "--".into(),
            "--privileged".into(),
            "".into(),
            "a,b=c".into(),
        ];
        service
            .env
            .push(("__TAKO_OCI_SECRET_resource0".into(), "ordinary".into()));
        service.secrets.push(crate::service::Secret {
            target: "/run/config".into(),
            uid: 0,
            gid: 0,
            mode: 0o444,
            value: "private\nvalue".into(),
        });
        let (mut sender, mut receiver) = UnixStream::pair().unwrap();
        send(&mut sender, &Request::Create(Box::new(service.clone())))
            .await
            .unwrap();
        let Request::Create(decoded) = receive(&mut receiver).await.unwrap() else {
            panic!("expected create")
        };
        assert_eq!(*decoded, service);
        assert!(!format!("{decoded:?}").contains("private"));
        #[cfg(target_os = "linux")]
        {
            let spec = crate::spec::Spec::try_from(*decoded).unwrap();
            assert_eq!(spec.env["__TAKO_OCI_SECRET_resource0"], "ordinary");
            assert_eq!(spec.secrets.len(), 1);
            assert!(!spec.options.contains_key("privileged"));
        }
    }

    #[tokio::test]
    async fn framing_refuses_oversize_before_reading_payload() {
        let (mut a, mut b) = UnixStream::pair().unwrap();
        check_peer(&a).unwrap();
        a.write_u32(u32::MAX).await.unwrap();
        assert!(receive::<Request>(&mut b).await.is_err());
    }
}

#[test]
fn installer_probe_requires_task_tcp_probes() {
    // The installer uses the same check on upgrade and rollback.
    assert_ne!(
        serde_json::to_value(Request::CheckRuntimeWithTcp).unwrap(),
        "RuntimeBackend"
    );
    for old in [r#""RuntimeBackend""#, r#""CheckRuntime""#] {
        assert!(serde_json::from_str::<Request>(old).is_err());
    }
}
