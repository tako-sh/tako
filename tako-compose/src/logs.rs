//! Stream application output without tying task lifetime to an observer.
use std::process::Stdio;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, DuplexStream};
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

type Sink = Arc<Mutex<DuplexStream>>;
const MAX_LINE: u64 = 64 * 1024;

/// Dropping the follower cancels only its stream readers.
pub struct LogFollower {
    pub stdout: Option<DuplexStream>,
    pub stderr: Option<DuplexStream>,
    tasks: Vec<JoinHandle<()>>,
}

impl Drop for LogFollower {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

impl LogFollower {
    fn pipes() -> (Self, DuplexStream, DuplexStream) {
        let (stdout, out) = tokio::io::duplex(8192);
        let (stderr, err) = tokio::io::duplex(8192);
        (
            Self {
                stdout: Some(stdout),
                stderr: Some(stderr),
                tasks: vec![],
            },
            out,
            err,
        )
    }

    pub fn is_finished(&self) -> bool {
        self.tasks.iter().all(JoinHandle::is_finished)
    }

    pub async fn new(ids: &[String]) -> Result<Self, String> {
        Self::subscribe(
            ids.iter()
                .map(|id| (id.as_str(), if ids.len() == 1 { "" } else { id.as_str() })),
        )
        .await
    }

    pub(crate) async fn compose(containers: &[crate::ServiceContainer]) -> Result<Self, String> {
        Self::subscribe(
            containers
                .iter()
                .map(|c| (c.id.as_str(), c.generation.as_str())),
        )
        .await
    }

    async fn subscribe<'a>(
        containers: impl Iterator<Item = (&'a str, &'a str)>,
    ) -> Result<Self, String> {
        let (mut observer, out, err) = Self::pipes();
        let outputs = [
            (false, Arc::new(Mutex::new(out))),
            (true, Arc::new(Mutex::new(err))),
        ];
        for (id, name) in containers {
            for (stderr, sink) in &outputs {
                let input = tako_oci::client::log_stream(id, *stderr, true).await?;
                observer
                    .tasks
                    .push(tokio::spawn(forward(input, sink.clone(), name.to_owned())));
            }
        }
        if observer.tasks.is_empty() {
            return Err("No containers to follow".into());
        }
        Ok(observer)
    }

    pub(crate) fn development(id: &str) -> Result<Self, String> {
        let mut child = crate::docker_command()
            .args(["logs", "--follow", "--tail", "100", id])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| e.to_string())?;
        let mut stdout = child.stdout.take().ok_or("No Docker stdout")?;
        let mut stderr = child.stderr.take().ok_or("No Docker stderr")?;
        let (mut observer, mut out, mut err) = Self::pipes();
        observer.tasks.push(tokio::spawn(async move {
            let _ = tokio::join!(
                tokio::io::copy(&mut stdout, &mut out),
                tokio::io::copy(&mut stderr, &mut err),
                child.wait(),
            );
        }));
        Ok(observer)
    }
}

async fn forward(input: DuplexStream, sink: Sink, name: String) {
    if name.is_empty() {
        let _ = tokio::io::copy(&mut BufReader::new(input), &mut *sink.lock().await).await;
        return;
    }
    let mut source = BufReader::new(input);
    let mut line = Vec::new();
    loop {
        line.clear();
        line.extend_from_slice(name.as_bytes());
        line.push(b' ');
        match (&mut source)
            .take(MAX_LINE)
            .read_until(b'\n', &mut line)
            .await
        {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                if sink.lock().await.write_all(&line).await.is_err() {
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn subscriptions_preserve_streams_prefixes_and_cancel_on_drop() {
        let (mut observer, out, err) = LogFollower::pipes();
        let (mut sender, input) = tokio::io::duplex(256);
        let (mut errors, error_input) = tokio::io::duplex(256);
        observer.tasks.push(tokio::spawn(forward(
            input,
            Arc::new(Mutex::new(out)),
            "db".into(),
        )));
        observer.tasks.push(tokio::spawn(forward(
            error_input,
            Arc::new(Mutex::new(err)),
            "web".into(),
        )));
        sender.write_all(b"ready\n").await.unwrap();
        errors.write_all(b"warning\n").await.unwrap();
        let mut line = String::new();
        BufReader::new(observer.stdout.take().unwrap())
            .read_line(&mut line)
            .await
            .unwrap();
        assert_eq!(line, "db ready\n");
        line.clear();
        BufReader::new(observer.stderr.take().unwrap())
            .read_line(&mut line)
            .await
            .unwrap();
        assert_eq!(line, "web warning\n");
        drop(observer);
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            assert_eq!(sender.read(&mut [0; 1]).await.unwrap(), 0);
            assert_eq!(errors.read(&mut [0; 1]).await.unwrap(), 0);
        })
        .await
        .unwrap();
    }
}
