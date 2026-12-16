//! Migrations cannot be retried just because the supervisor lost parenthood.
//! A transient user service reaps the foreground launcher and publishes its outcome
//! independently of the daemon. A durable claim precedes any dispatch.

use super::{DEADLINE, valid_id};
use rustix::fs::inotify::{self, CreateFlags, WatchFlags};
use serde_json::{Value, json};
use std::{
    env,
    fs::{self, File},
    io::{Error, ErrorKind, Read, Result, Write},
    os::unix::fs::MetadataExt,
    path::Path,
};
use tokio::{io::unix::AsyncFd, process::Command, time::timeout};

const CLAIM: &str = "job.claim";
const RESULT: &str = "job.result";
const UNKNOWN: &str = "release job outcome unknown; refusing to replay";

fn publish(bundle: &Path, file: &str, bytes: &[u8]) -> Result<()> {
    let mut tmp = tempfile::NamedTempFile::new_in(bundle)?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    tmp.persist_noclobber(bundle.join(file))
        .map_err(|e| e.error)?;
    File::open(bundle)?.sync_all()
}

pub(super) fn claimed(bundle: &Path, id: &str) -> Result<Option<String>> {
    let attempt = match fs::read_to_string(bundle.join(CLAIM)) {
        Err(e) if e.kind() == ErrorKind::NotFound => {
            if bundle.join(RESULT).try_exists()? {
                return Err(Error::other(UNKNOWN));
            }
            return Ok(None);
        }
        other => other?,
    };
    let valid = attempt
        .strip_prefix(&format!("{id}-"))
        .is_some_and(|nonce| nonce.len() == 32 && nonce.bytes().all(|b| b.is_ascii_hexdigit()));
    if !valid {
        return Err(Error::other(UNKNOWN));
    }
    Ok(Some(attempt))
}

fn exit_code(result: &str, kind: &str, status: &str) -> Option<i32> {
    match (result, kind, status.parse::<u8>().ok()?) {
        ("success", "exited", 0) => Some(0),
        ("exit-code", "exited", code) if code != 0 => Some(i32::from(code)),
        _ => None,
    }
}

// Executed by the user manager in the private bundle directory, with no
// application-controlled arguments, environment or mounts.
pub(super) fn record(args: &[String]) -> Result<()> {
    let [attempt] = args else {
        return Err(Error::other("invalid job recorder arguments"));
    };
    let dir = env::current_dir()?;
    let meta = dir.metadata()?;
    let (id, _) = attempt
        .split_once('-')
        .ok_or(Error::other("invalid job identity"))?;
    if !valid_id(id)
        || meta.uid() == 0
        || meta.uid() != rustix::process::geteuid().as_raw()
        || meta.mode() & 0o077 != 0
        || claimed(&dir, id)?.as_ref() != Some(attempt)
    {
        return Err(Error::other("unexpected job recorder identity"));
    }
    let result = env::var("SERVICE_RESULT").unwrap_or_default();
    let kind = env::var("EXIT_CODE").unwrap_or_default();
    let status = env::var("EXIT_STATUS").unwrap_or_default();
    let record = json!({"attempt":attempt,"result":result,"kind":kind,"status":status});
    publish(&dir, RESULT, &serde_json::to_vec(&record)?)
}

fn unit(attempt: &str) -> String {
    format!("tako-job-{attempt}.service")
}

fn literal(path: &Path) -> Result<&str> {
    path.to_str()
        .filter(|s| {
            path.is_absolute()
                && s.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"/._-".contains(&c))
        })
        .ok_or(Error::other("invalid systemd launch path"))
}

pub(super) async fn launch(bundle: &Path, id: &str, logs: bool, native: bool) -> Result<String> {
    let mut nonce = [0; 16];
    File::open("/dev/urandom")?.read_exact(&mut nonce)?;
    let attempt = format!("{id}-{}", hex::encode(nonce));
    // A live daemon may still run the unlinked executable after an
    // atomic upgrade. The user manager needs the stable installed path.
    let exe = match env::var_os("TAKO_RUNTIME_BINARY") {
        Some(path) => path.into(),
        None => env::current_exe()?,
    };
    let exe = literal(&exe)?;
    // The installed entry script also dispatches jobs after a rollback.
    // Direct invocations without the installer use the server itself.
    let launcher = env::var_os("TAKO_RUNTIME_LAUNCHER");
    let launcher = match &launcher {
        Some(path) => literal(Path::new(path))?,
        None => exe,
    };
    let work = literal(bundle)?;
    let owner = fs::read_to_string(crate::run_dir().join("owner.pid"))?
        .trim()
        .parse::<u32>()
        .map_err(Error::other)?;
    if owner <= 1 {
        return Err(Error::other("invalid runtime namespace owner"));
    }
    for namespace in ["user", "mnt", "net"] {
        if fs::metadata(format!("/proc/{owner}/ns/{namespace}"))?.ino()
            != fs::metadata(format!("/proc/self/ns/{namespace}"))?.ino()
        {
            return Err(Error::other("unexpected runtime owner namespace"));
        }
    }
    publish(bundle, CLAIM, attempt.as_bytes())?;
    // Only the foreground runtime remains during the job. No long-lived systemd-run --wait
    // client, recorder daemon, or helper in the application namespace.
    let mut command = Command::new("systemd-run");
    command
        .current_dir(bundle)
        .args([
            "--user",
            "--quiet",
            "--collect",
            "--service-type=exec",
            "--expand-environment=no",
            "--same-dir",
        ])
        .arg(format!("--unit={}", unit(&attempt)))
        .arg("--property=Restart=no")
        .arg("--property=StandardOutput=null")
        .arg("--property=StandardError=null")
        .arg(format!(
            "--property=ExecStopPost={exe} runtime-record {attempt}"
        ));
    if native && let Some(root) = env::var_os("TAKO_DATA_DIR") {
        command.arg(format!(
            "--setenv=TAKO_DATA_DIR={}",
            literal(Path::new(&root))?
        ));
    }
    command
        .arg(launcher)
        .arg("runtime-exec")
        .arg(owner.to_string());
    if logs && !native {
        // The shell only redirects descriptors and execs crun. Both FIFO
        // ends stay open across a daemon restart, including for short jobs.
        command.args([
            "/bin/sh",
            "-ec",
            super::logs::JOB_REDIRECT,
            "tako-job",
            work,
        ]);
    }
    if native {
        command
            .arg(super::runtime::binary()?)
            .arg("task-job")
            .arg(work)
            .arg(if logs { "logs" } else { "quiet" });
    } else {
        command.args([
            "crun",
            "--root",
            &format!("{work}/states"),
            "--systemd-cgroup",
            "run",
            "--pid-file",
            &format!("{work}/pid"),
            "-b",
            work,
            id,
        ]);
    }
    let status = timeout(DEADLINE, command.kill_on_drop(true).status()).await??;
    if !status.success() {
        return Err(Error::other(UNKNOWN));
    }
    Ok(attempt)
}

pub(super) fn recorded(bundle: &Path, attempt: &str) -> Result<Option<i32>> {
    let data = match fs::read(bundle.join(RESULT)) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        other => other?,
    };
    let record: Value = serde_json::from_slice(&data)?;
    if record["attempt"] != attempt {
        return Err(Error::other("stale job result"));
    }
    let field = |k: &str| record[k].as_str().unwrap_or_default();
    Ok(Some(
        exit_code(field("result"), field("kind"), field("status")).unwrap_or(-1),
    ))
}

pub(super) async fn live(attempt: &str) -> Result<bool> {
    let state = timeout(
        DEADLINE,
        Command::new("systemctl")
            .args(["--user", "show", "--property=LoadState", "--value"])
            .arg(unit(attempt))
            .kill_on_drop(true)
            .output(),
    )
    .await??;
    Ok(state.status.success() && state.stdout == b"loaded\n")
}

pub(super) async fn wait(bundle: &Path, attempt: &str) -> Result<i32> {
    // Subscribe before reading. The user manager may already have collected
    // the service and no longer remember its exit status.
    let fd = inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK)?;
    inotify::add_watch(&fd, bundle, WatchFlags::MOVED_TO | WatchFlags::CREATE)?;
    // SAFETY: registration owns the unmodified inotify descriptor exclusively.
    let events = unsafe { AsyncFd::register(File::from(fd)) }?;
    timeout(DEADLINE, async {
        loop {
            if let Some(code) = recorded(bundle, attempt)? {
                return Ok(code);
            }
            let mut ready = events.readable().await?;
            if let Ok(read) = ready.try_io(|watch| watch.get_ref().read(&mut [0; 4096])) {
                read?;
            }
        }
    })
    .await
    .map_err(|_| Error::other(UNKNOWN))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durable_claim_and_receipt_cannot_be_replaced_or_replayed() {
        let dir = tempfile::tempdir().unwrap();
        let id = "a".repeat(64);
        let attempt = format!("{id}-{}", "1".repeat(32));
        assert!(claimed(dir.path(), &id).unwrap().is_none());
        publish(dir.path(), CLAIM, attempt.as_bytes()).unwrap();
        assert!(publish(dir.path(), CLAIM, b"replace").is_err());
        assert!(claimed(dir.path(), &"b".repeat(64)).is_err());
        assert_eq!(claimed(dir.path(), &id).unwrap(), Some(attempt.clone()));
        let receipt = json!({"attempt":attempt,"result":"exit-code","kind":"exited","status":"42"});
        publish(dir.path(), RESULT, &serde_json::to_vec(&receipt).unwrap()).unwrap();
        assert_eq!(recorded(dir.path(), &attempt).unwrap(), Some(42));
        assert!(recorded(dir.path(), "old").is_err());
        assert!(publish(dir.path(), RESULT, b"0").is_err());
    }

    #[test]
    fn ambiguous_termination_never_authorizes_release() {
        assert_eq!(exit_code("success", "exited", "0"), Some(0));
        assert_eq!(exit_code("exit-code", "exited", "255"), Some(255));
        assert_eq!(exit_code("signal", "killed", "KILL"), None);
        assert_eq!(exit_code("timeout", "exited", "0"), None);
        assert_eq!(exit_code("exit-code", "exited", "256"), None);
    }
}
