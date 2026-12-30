//! Bounded health probes and diagnostics inside an existing task. Reuse its
//! approved OCI process identity and capability restrictions for every exec.

use super::{Response, Task, message, process::Process};
use rustix::process::Signal;
use std::{
    fs,
    io::{Error, ErrorKind, Result},
    path::Path,
    process::{Output, Stdio},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::Child,
    sync::oneshot,
    time::{sleep, timeout},
};

const LIMIT: usize = 64 * 1024;

async fn capture(stream: impl AsyncRead + Unpin) -> Result<Vec<u8>> {
    let mut data = Vec::new();
    stream.take(LIMIT as u64 + 1).read_to_end(&mut data).await?;
    if data.len() > LIMIT {
        return Err(Error::other("task exec output exceeds 64 KiB"));
    }
    Ok(data)
}

impl Task {
    pub async fn exec(&self, args: &[String]) -> Response<Output> {
        self.exec_input(args, Vec::new()).await
    }

    pub async fn exec_input(&self, args: &[String], input: Vec<u8>) -> Response<Output> {
        self.run_exec(args, input, Duration::from_secs(15)).await
    }

    pub async fn probe(&self, args: &[String], timeout: Duration) -> Response<Output> {
        self.run_exec(args, Vec::new(), timeout).await
    }

    pub(crate) async fn run_exec(
        &self,
        args: &[String],
        input: Vec<u8>,
        deadline: Duration,
    ) -> Response<Output> {
        if args.first().is_none_or(|arg| arg.is_empty())
            || args.len() > 1024
            || args.iter().any(|arg| arg.contains('\0'))
            || args.iter().map(String::len).sum::<usize>() > LIMIT
            || input.len() > LIMIT
        {
            return Err("invalid or oversized task exec request".into());
        }
        // The health observer may be aborted at any await point. Keep the
        // operation lock and temporary PID file alive until the in-container
        // process and its tako-run helper have been stopped and collected.
        let task = self.clone();
        let args = args.to_owned();
        let (mut reply, receiver) = oneshot::channel();
        tokio::spawn(async move {
            let _guard = tokio::select! {
                biased;
                _ = reply.closed() => return,
                guard = task.inner.operations.lock() => guard,
            };
            let result = task.exec_locked(&args, input, deadline, &mut reply).await;
            let _ = reply.send(result);
        });
        receiver
            .await
            .map_err(|_| "task exec observer stopped")?
            .map_err(message)
    }

    async fn exec_locked(
        &self,
        args: &[String],
        input: Vec<u8>,
        deadline: Duration,
        reply: &mut oneshot::Sender<Result<Output>>,
    ) -> Result<Output> {
        let task = &self.inner;
        let live = task.live().ok_or(Error::other("task is not running"))?;
        if !live.process.running()? {
            return Err(Error::other("task exited"));
        }
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let dir = tempfile::Builder::new()
            .prefix(".exec-")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(&task.bundle)?;
        let process = dir.path().join("process.json");
        let pid = dir.path().join("pid");
        let mut file = fs::File::options()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&process)?;
        super::runtime::verify(&task.bundle)?;
        serde_json::to_writer(&mut file, args)?;
        drop(file);
        let mut command = super::runtime::command()?;
        command
            .arg("task-exec")
            .arg(&task.id)
            .arg(live.process.pid.to_string())
            .arg(
                dir.path()
                    .file_name()
                    .ok_or(Error::other("invalid exec path"))?,
            );
        let child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        supervise(
            child,
            input,
            deadline,
            reply,
            &pid,
            &task.id,
            live.process.pid,
        )
        .await
    }
}

async fn supervise(
    mut child: Child,
    input: Vec<u8>,
    deadline: Duration,
    reply: &mut oneshot::Sender<Result<Output>>,
    pid: &Path,
    id: &str,
    init: u32,
) -> Result<Output> {
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let run = async {
        let send = async move {
            match stdin.write_all(&input).await {
                Err(e) if e.kind() == ErrorKind::BrokenPipe => Ok(()),
                result => result,
            }
        };
        let (status, stdout, stderr, _) =
            tokio::try_join!(child.wait(), capture(stdout), capture(stderr), send)?;
        Ok(Output {
            status,
            stdout,
            stderr,
        })
    };
    let result = tokio::select! {
        biased;
        _ = reply.closed() => Err(Error::new(ErrorKind::Interrupted, "task exec cancelled")),
        output = timeout(deadline, run) => output.unwrap_or_else(|_| Err(Error::new(ErrorKind::TimedOut, "task exec timed out"))),
    };
    if result.is_err() {
        // Cancellation can arrive before tako-run has written the PID file.
        // Give it a bounded window, then kill the exact in-container exec
        // process and the whole per-exec cgroup subtree.
        for ms in [1, 2, 4, 8, 16, 32, 64, 128] {
            if !matches!(child.try_wait(), Ok(None)) {
                break;
            }
            if let Ok(process) = Process::from_file(pid, id)
                && process.pid != init
                && matches!(child.try_wait(), Ok(None))
            {
                let _ = process.signal(Signal::KILL);
                break;
            }
            sleep(Duration::from_millis(ms)).await;
        }
        let _ = super::runtime::kill_exec(id).await;
        // The helper removes the exec cgroup after its child exits. Await
        // that cleanup before falling back to killing the helper itself.
        if timeout(Duration::from_secs(3), child.wait()).await.is_err() {
            let _ = child.kill().await;
            let _ = super::runtime::kill_exec(id).await;
            let _ = timeout(Duration::from_secs(1), child.wait()).await;
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn cancelling_the_monitor_reaps_an_in_flight_exec_before_its_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let child = tokio::process::Command::new("sleep")
            .arg("30")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let child_path = format!("/proc/{}", child.id().unwrap());
        let (mut reply, receiver) = oneshot::channel();
        let pid = dir.path().join("pid");
        let exec = supervise(
            child,
            Vec::new(),
            Duration::from_secs(30),
            &mut reply,
            &pid,
            "a",
            1,
        );
        let cancel = async {
            sleep(Duration::from_millis(10)).await;
            drop(receiver);
        };
        let (result, ()) = timeout(Duration::from_secs(5), async { tokio::join!(exec, cancel) })
            .await
            .unwrap();
        assert_eq!(result.unwrap_err().kind(), ErrorKind::Interrupted);
        assert!(!Path::new(&child_path).exists());
    }

    #[tokio::test]
    async fn timeout_reaps_an_in_flight_exec_process() {
        let dir = tempfile::tempdir().unwrap();
        let child = tokio::process::Command::new("sleep")
            .arg("30")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let child_path = format!("/proc/{}", child.id().unwrap());
        let (mut reply, _receiver) = oneshot::channel();
        let pid = dir.path().join("pid");
        let exec = supervise(
            child,
            Vec::new(),
            Duration::from_millis(50),
            &mut reply,
            &pid,
            "a",
            1,
        );
        let result = timeout(Duration::from_secs(8), exec).await.unwrap();
        assert_eq!(result.unwrap_err().kind(), ErrorKind::TimedOut);
        assert!(!Path::new(&child_path).exists());
    }

    #[tokio::test]
    async fn caps_output_even_if_the_task_keeps_writing() {
        let bytes = vec![0; LIMIT + 1];
        assert_eq!(capture(&bytes[..LIMIT]).await.unwrap().len(), LIMIT);
        assert!(capture(bytes.as_slice()).await.is_err());
    }
}
