use roka_oci::{
    client,
    service::{Mount, Network, Service},
};
use std::{
    fs, io,
    os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    time::Duration,
};
use tako_images::ImageError;
use tako_images::worker::{IMAGE, Worker, read_worker_frame_async, write_worker_frame_async};
use tokio::{
    io::AsyncReadExt,
    net::{UnixListener, UnixStream},
    time::timeout,
};

const WORKER: &str = "/usr/local/bin/tako-image-worker";
const MOUNT: &str = "/run/tako-images";

fn service(dir: &Path) -> Result<Service, String> {
    let name = dir
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|name| {
            name.strip_prefix("worker-")
                .is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric()))
        })
        .ok_or("Invalid worker name")?;
    let mut task = Service::new(IMAGE, Some(&format!("tako-images-{name}")));
    task.labels.extend([
        ("sh.tako.managed".into(), "true".into()),
        ("sh.tako.kind".into(), "system".into()),
        ("sh.tako.service".into(), "images".into()),
        ("sh.tako.version".into(), IMAGE.into()),
    ]);
    task.mounts.push(Mount::bind(
        dir.to_str().ok_or("Invalid worker path")?,
        MOUNT,
        true,
    )?);
    task.program.entrypoint = Some(vec![format!("{MOUNT}/worker")]);
    task.program.command = vec![format!("{MOUNT}/worker.sock")];
    task.user = Some("65534:65534".into());
    task.cap_drop.push("ALL".into());
    // Give each worker an internal bridge without DNS, peers or published ports.
    task.networks.push(Network {
        internal: true,
        dns: false,
        ..Network::named(format!("tako-images-{name}"))
    });
    task.read_only = true;
    task.disable_logs = true;
    task.limits.memory = Some("1g".into());
    task.limits.cpus = Some("1".into());
    task.limits.pids = Some("64".into());
    task.limits.nofile = Some(128);
    task.env.push(("RAYON_NUM_THREADS".into(), "2".into()));
    task.stop_timeout = Some(2);
    Ok(task)
}

type Generation = (u64, u64);

fn generation(meta: fs::Metadata) -> Generation {
    (meta.dev(), meta.ino())
}

fn prepare(root: &Path, worker: &Path) -> io::Result<(tempfile::TempDir, Generation)> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(root)?;
    let meta = root.symlink_metadata()?;
    if !meta.is_dir() || meta.mode() & 0o777 != 0o700 || meta.uid() != unsafe { libc::geteuid() } {
        return Err(io::Error::other("Image pool directory must be private"));
    }
    let dir = tempfile::Builder::new()
        .prefix("worker-")
        .tempdir_in(root)?;
    let mut source = fs::File::open(worker)?;
    let mut dest = fs::File::create_new(dir.path().join("worker"))?;
    // Only the worker and a one-use socket enter the mount. In particular
    // there is no path back to the release tree, source cache or secrets.
    io::copy(&mut source, &mut dest)?;
    dest.set_permissions(fs::Permissions::from_mode(0o555))?;
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o711))?;
    Ok((dir, generation(source.metadata()?)))
}

struct Task(Option<String>);

impl Task {
    async fn connect(id: &str, listener: UnixListener) -> io::Result<UnixStream> {
        client::start(id).await.map_err(io::Error::other)?;
        timeout(Duration::from_secs(5), async {
            let (mut socket, _) = listener.accept().await?;
            if socket.read_u8().await? != b'R' {
                return Err(io::Error::other("Unexpected worker handshake"));
            }
            Ok(socket)
        })
        .await?
    }

    async fn stop(mut self) {
        // Keep the drop guard armed if shutdown itself gets cancelled.
        if let Some(id) = &self.0 {
            Self::remove(id).await;
            self.0 = None;
        }
    }

    async fn remove(id: &str) {
        let _ = client::stop(id, 2).await;
        if let Err(error) = client::remove(id).await {
            tracing::warn!(%error, "Failed to remove image task");
        }
    }
}

// Covers cancellation during startup, request cancellation, and losing the
// client mid-frame. On proxy process death the socket independently hits EOF.
impl Drop for Task {
    fn drop(&mut self) {
        if let Some(id) = self.0.take()
            && let Ok(rt) = tokio::runtime::Handle::try_current()
        {
            rt.spawn(async move { Self::remove(&id).await });
        }
    }
}

pub(super) struct ImageWorkerProcess {
    socket: UnixStream,
    task: Task,
    generation: Generation,
}

impl ImageWorkerProcess {
    async fn start() -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        static PULL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        {
            let _lock = PULL.lock().await;
            let image = IMAGE;
            if client::inspect_image(image).await.is_err() {
                let id = client::pull(image, None).await?;
                client::image_tag(&id, image).await?;
            }
        }
        // A SIGKILLed proxy cannot remove its stopped workers. Never touch
        // running workers owned by a draining or replacement proxy.
        for old in client::list(&[
            "sh.tako.kind=system".into(),
            "sh.tako.service=images".into(),
        ])
        .await?
        {
            if old["state"] == "exited"
                && let Some(id) = old["id"].as_str()
            {
                let _ = client::remove(id).await;
            }
        }
        let root = std::env::var_os("TAKO_DATA_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| "/opt/tako".into())
            .join("runtime/images");
        let (dir, generation) =
            tokio::task::spawn_blocking(move || prepare(&root, Path::new(WORKER))).await??;
        let path = dir.path().join("worker.sock");
        let listener = UnixListener::bind(&path)?;
        // The outer 0700 directory protects this socket on the host. Only
        // the remapped container UID has access through the private bind.
        fs::set_permissions(&path, fs::Permissions::from_mode(0o666))?;
        let id = client::create(service(dir.path())?).await?;
        let task = Task(Some(id.clone()));
        let socket = match Task::connect(&id, listener).await {
            Ok(socket) => socket,
            Err(error) => {
                task.stop().await;
                return Err(error.into());
            }
        };
        // Both directory entries can disappear once exec and connect finish.
        drop(dir);
        Ok(Self {
            socket,
            task,
            generation,
        })
    }
}

impl Worker for ImageWorkerProcess {
    async fn spawn(app_name: &str) -> Result<Self, ImageError> {
        timeout(Duration::from_secs(90), Self::start())
            .await
            .map_err(|_| {
                tracing::warn!(app=%app_name, "Image worker startup timed out");
                ImageError::TransformFailed
            })?
            .map_err(|error| {
                tracing::warn!(%error, app=%app_name, "Image worker startup failed");
                ImageError::TransformFailed
            })
    }

    fn is_running(&mut self) -> bool {
        fs::metadata(WORKER).is_ok_and(|meta| generation(meta) == self.generation)
            && matches!(self.socket.try_read(&mut [0]), Err(e) if e.kind() == io::ErrorKind::WouldBlock)
    }

    async fn request(&mut self, app_name: &str, input: &[u8]) -> Result<Vec<u8>, ImageError> {
        write_worker_frame_async(&mut self.socket, input).await?;
        read_worker_frame_async(&mut self.socket)
            .await
            .inspect_err(|error| {
                tracing::warn!(%error, app=%app_name, "Image worker response failed");
            })
    }

    async fn stop(self) {
        drop(self.socket);
        self.task.stop().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_receives_only_one_read_only_mount_and_a_private_network() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("images");
        let exe = dir.path().join("binary");
        fs::write(&exe, b"release").unwrap();
        let (bundle, initial) = prepare(&root, &exe).unwrap();
        assert_eq!(initial, generation(exe.metadata().unwrap()));
        assert_eq!(fs::read(bundle.path().join("worker")).unwrap(), b"release");
        let task = service(bundle.path()).unwrap();
        assert!(task.read_only && task.ports.is_empty());
        let [network] = task.networks.as_slice() else {
            panic!("expected a dedicated worker network");
        };
        assert!(network.internal && !network.dns && network.native_id.is_none());
        assert!(task.image.contains("@sha256:") && task.restart.is_none());
        assert!(
            matches!(&task.mounts[..], [Mount::Bind { read_only: true, target, .. }] if target == MOUNT)
        );
        assert_eq!(task.cap_drop, ["ALL"]);
        assert_eq!(task.user.as_deref(), Some("65534:65534"));
        #[cfg(target_os = "linux")]
        roka_oci::spec::Spec::try_from(task).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(prepare(&root, &exe).is_err());
    }
}
