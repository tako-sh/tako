//! Jobs and detached tasks never receive the regular log descriptor.
//! Kernel pipes provide bounded buffering and backpressure while the runtime
//! is restarting. Only the daemon writes the service-private disk rings.
use crate::client::logs;
use rustix::fs::{CWD, Mode, mkfifoat};
use std::{
    fs::{self, File},
    io::{Error, ErrorKind, Read, Result},
    os::unix::fs::{
        DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt, lchown,
    },
    path::Path,
    process::Stdio,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::unix::AsyncFd,
    sync::{mpsc, oneshot},
};

// Static shell text with no app input. The service manager supplies only
// runtime-controlled crun arguments as positional arguments.
pub(super) const JOB_REDIRECT: &str = r#"cd "$1"; shift; test -p stdout.pipe && test -p stderr.pipe || exit 125; exec "$@" 1<>stdout.pipe 2<>stderr.pipe"#;

type Flush = oneshot::Sender<()>;
pub(super) struct Output {
    senders: [mpsc::Sender<Flush>; 2],
}

fn pipe(bundle: &Path, name: &str, reader: bool) -> Result<File> {
    let path = bundle.join(format!("{name}.pipe"));
    if reader {
        match mkfifoat(CWD, &path, Mode::RUSR | Mode::WUSR) {
            Ok(()) | Err(rustix::io::Errno::EXIST) => (),
            Err(e) => return Err(e.into()),
        }
        // A container can change its own stdout descriptor's mode or owner.
        // Restore those on adoption so one task cannot block daemon recovery.
        // Only the daemon can replace directory entries in this private bundle.
        let meta = path.symlink_metadata()?;
        if !meta.file_type().is_fifo() || meta.nlink() != 1 {
            return Err(Error::other("Unexpected task pipe entry"));
        }
        let uid = rustix::process::geteuid().as_raw();
        let gid = rustix::process::getegid().as_raw();
        if meta.uid() != uid || meta.gid() != gid {
            lchown(&path, Some(uid), Some(gid))?;
        }
        if meta.mode() & 0o7777 != 0o600 {
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        }
    }
    let flags = if reader { libc::O_NONBLOCK } else { 0 };
    let file = File::options()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | flags)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.file_type().is_fifo()
        || meta.nlink() != 1
        || meta.mode() & 0o077 != 0
        || meta.uid() != rustix::process::geteuid().as_raw()
    {
        return Err(Error::other("Unsafe task output pipe"));
    }
    Ok(file)
}

pub(super) fn stdio(bundle: &Path, name: &str, enabled: bool) -> Result<Stdio> {
    if enabled {
        Ok(pipe(bundle, name, false)?.into())
    } else {
        Ok(Stdio::null())
    }
}

impl Output {
    pub(super) fn open(directory: &Path, bundle: &Path, option: Option<&str>) -> Result<Self> {
        let capacity = match option {
            Some(s) => {
                let value = s
                    .strip_prefix("max-size=")
                    .ok_or(Error::other("Unsupported log option"))?;
                (crate::spec::limits::bytes(value).map_err(Error::other)? as u64).min(logs::MAX)
            }
            None => 10 * 1024 * 1024,
        };
        match fs::DirBuilder::new().mode(0o700).create(directory) {
            Ok(()) => (),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => (),
            Err(e) => return Err(e),
        }
        let meta = directory.symlink_metadata()?;
        if !meta.is_dir()
            || meta.mode() & 0o077 != 0
            || meta.uid() != rustix::process::geteuid().as_raw()
        {
            return Err(Error::other("Unsafe task log directory"));
        }
        let attach = |name: &str| -> Result<_> {
            let file = logs::create(&directory.join(format!("{name}.log")), capacity)?;
            // SAFETY: registration owns this nonblocking FIFO descriptor exclusively.
            let reader = unsafe { AsyncFd::register(pipe(bundle, name, true)?) }?;
            let (send, recv) = mpsc::channel(1);
            tokio::spawn(async move {
                if let Err(e) = drain(reader, Arc::new(file), recv).await {
                    tracing::error!(%e,"Task output pipe failed");
                }
            });
            Ok(send)
        };
        Ok(Self {
            senders: [attach("stdout")?, attach("stderr")?],
        })
    }

    pub(super) async fn flush(&self) {
        // A completion receipt must not race the final reader wakeup. Drain
        // to WouldBlock after all writers exit before publishing task status.
        for stream in &self.senders {
            let (send, recv) = oneshot::channel();
            let wait = async {
                stream.send(send).await.map_err(|_| ())?;
                recv.await.map_err(|_| ())
            };
            if !matches!(
                tokio::time::timeout(Duration::from_secs(2), wait).await,
                Ok(Ok(()))
            ) {
                tracing::warn!("Task output did not drain before exit");
            }
        }
    }
}

fn chunk(mut reader: &File) -> Result<Vec<u8>> {
    let mut bytes = vec![0; 64 * 1024];
    let n = reader.read(&mut bytes)?;
    bytes.truncate(n);
    Ok(bytes)
}

async fn drain(
    reader: AsyncFd<File>,
    file: Arc<File>,
    mut requests: mpsc::Receiver<Flush>,
) -> Result<()> {
    let mut flush: Option<Flush> = None;
    let mut failed = false;
    loop {
        let result = if flush.is_some() {
            chunk(reader.get_ref())
        } else {
            tokio::select! {
                biased;
                request=requests.recv()=>{
                    let Some(request)=request else{return Ok(())};
                    flush=Some(request);
                    continue
                }
                ready=reader.readable()=>{
                    match ready?.try_io(|fd|chunk(fd.get_ref())){
                        Ok(result)=>result,
                        Err(_)=>continue
                    }
                }
            }
        };
        let data = match result {
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                if let Some(complete) = flush.take() {
                    let _ = complete.send(());
                }
                continue;
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            other => other?,
        };
        let sink = file.clone();
        // Continue draining a full disk to keep the application responsive.
        // Rate-limit diagnostics until the next successful write.
        match tokio::task::spawn_blocking(move || logs::append(&sink, &data)).await? {
            Ok(()) => failed = false,
            Err(e) if !failed => {
                tracing::warn!(%e,"Discarding task output after log write error");
                failed = true
            }
            Err(_) => (),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tokio::{io::AsyncReadExt, time::timeout};

    async fn tail(dir: &Path, name: &str) -> Vec<u8> {
        let mut stream = logs::stream(&dir.join(format!("{name}.log")), false)
            .await
            .unwrap();
        let mut bytes = Vec::new();
        stream.read_to_end(&mut bytes).await.unwrap();
        bytes
    }

    #[tokio::test]
    async fn short_job_final_writes_visible_before_receipt() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("logs");
        let output = Output::open(&dir, temp.path(), None).unwrap();
        let status = tokio::process::Command::new("/bin/sh")
            .current_dir("/")
            .args([
                "-ec",
                JOB_REDIRECT,
                "tako-job",
                temp.path().to_str().unwrap(),
                "/bin/sh",
                "-c",
                "echo done; echo warning >&2",
            ])
            .status()
            .await
            .unwrap();
        assert!(status.success());
        output.flush().await;
        assert_eq!(tail(&dir, "stdout").await, b"done\n");
        assert_eq!(tail(&dir, "stderr").await, b"warning\n");
    }

    #[tokio::test]
    async fn disabled_logs_still_have_readable_empty_streams() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("logs");
        let output = Output::open(&dir, temp.path(), None).unwrap();
        let status = tokio::process::Command::new("/bin/sh")
            .args(["-c", "echo output; echo error >&2"])
            .stdout(stdio(temp.path(), "stdout", false).unwrap())
            .stderr(stdio(temp.path(), "stderr", false).unwrap())
            .status()
            .await
            .unwrap();
        assert!(status.success());
        output.flush().await;
        for name in ["stdout", "stderr"] {
            assert!(tail(&dir, name).await.is_empty());
        }
    }

    #[tokio::test]
    async fn follow_wraps_and_reconnects_without_replaying_after_restart() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("logs");
        let attach = || Output::open(&dir, temp.path(), Some("max-size=8")).unwrap();
        let output = attach();
        let mut app = pipe(temp.path(), "stdout", false).unwrap();
        let path = dir.join("stdout.log");
        let mut follow = logs::stream(&path, true).await.unwrap();
        let mut data = [0; 6];
        app.write_all(b"012345").unwrap();
        output.flush().await;
        timeout(Duration::from_secs(3), follow.read_exact(&mut data))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&data, b"012345");
        drop(output);
        tokio::task::yield_now().await;
        app.set_permissions(fs::Permissions::from_mode(0o666))
            .unwrap();
        app.write_all(b"6789ab").unwrap();
        let next = attach();
        assert_eq!(app.metadata().unwrap().mode() & 0o777, 0o600);
        next.flush().await;
        timeout(Duration::from_secs(3), follow.read_exact(&mut data))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&data, b"6789ab");
        assert_eq!(tail(&dir, "stdout").await, b"456789ab");
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(
            timeout(Duration::from_secs(3), follow.read(&mut data))
                .await
                .unwrap()
                .unwrap(),
            0
        );
    }

    #[tokio::test]
    async fn noisy_output_retains_only_its_configured_tail() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("logs");
        let output = Output::open(&dir, temp.path(), Some("max-size=2k")).unwrap();
        let mut app = pipe(temp.path(), "stdout", false).unwrap();
        let data = (0..500_000).map(|n| (n % 251) as u8).collect::<Vec<_>>();
        let expected = data[data.len() - 2048..].to_vec();
        tokio::task::spawn_blocking(move || app.write_all(&data))
            .await
            .unwrap()
            .unwrap();
        output.flush().await;
        assert_eq!(tail(&dir, "stdout").await, expected);
        assert!(dir.join("stdout.log").metadata().unwrap().len() <= 2048 + 24);
        assert!(
            temp.path()
                .join("stdout.pipe")
                .metadata()
                .unwrap()
                .file_type()
                .is_fifo()
        );
    }
}
