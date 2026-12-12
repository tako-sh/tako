//! One trusted release hook per private bundle. A lost supervisor cannot reap
//! the adopted process, so the user manager owns foreground crun and invokes a
//! short-lived exit recorder. A durable dispatch claim forbids automatic replay.

use rustix::fs::inotify::{self, CreateFlags, WatchFlags};
use serde_json::{Value, json};
use std::{
    env,
    fs::{self, File},
    io::{Error, ErrorKind, Read, Result, Write},
    path::Path,
    time::Duration,
};
use tokio::{io::unix::AsyncFd, process::Command, time::timeout};

const CLAIM: &str = "job.claim";
const RESULT: &str = "job.result";
const UNKNOWN: &str = "release job outcome unknown; refusing to replay";

fn publish(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut tmp = tempfile::NamedTempFile::new_in(".")?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    tmp.persist_noclobber(path).map_err(|e| e.error)?;
    File::open(".")?.sync_all()
}

fn name() -> Result<String> {
    let id = fs::read_to_string("name")?;
    if id.len() != 12 || !id.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Err(Error::other("invalid job name"));
    }
    Ok(id)
}

fn claimed(id: &str) -> Result<String> {
    let attempt = fs::read_to_string(CLAIM)?;
    let valid = attempt
        .strip_prefix(&format!("{id}-"))
        .is_some_and(|nonce| nonce.len() == 32 && nonce.bytes().all(|b| b.is_ascii_hexdigit()));
    if !valid {
        return Err(Error::other(UNKNOWN));
    }
    Ok(attempt)
}

fn exit_code(result: &str, kind: &str, status: &str) -> Option<u8> {
    match (result, kind, status.parse::<u8>().ok()?) {
        ("success", "exited", 0) => Some(0),
        ("exit-code", "exited", code) if code != 0 => Some(code),
        _ => None, // A timeout, signal or missing status cannot prove success.
    }
}

// ExecStopPost runs independently of the supervisor, including while that
// supervisor holds the bundle lock. Publish only to the matching attempt.
pub(super) fn record_exit(attempt: &str) -> Result<()> {
    if claimed(&name()?)? != attempt {
        return Err(Error::other("stale job recorder"));
    }
    let result = env::var("SERVICE_RESULT").unwrap_or_default();
    let kind = env::var("EXIT_CODE").unwrap_or_default();
    let status = env::var("EXIT_STATUS").unwrap_or_default();
    let record = json!({
        "attempt": attempt, "service_result": result, "exit_kind": kind,
        "exit_status": status, "exit_code": exit_code(&result, &kind, &status),
    });
    publish(Path::new(RESULT), &serde_json::to_vec(&record)?)
}

async fn dispatch(id: &str, attempt: &str) -> Result<()> {
    let exe = env::current_exe()?;
    // ExecStopPost is parsed as a systemd command. Use only a literal path
    // and the generated attempt ID, with no shell or environment expansion.
    let exe = exe
        .to_str()
        .filter(|s| {
            s.bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"/._-".contains(&c))
        })
        .ok_or(Error::other("unsupported benchmark executable path"))?;
    let status = Command::new("systemd-run")
        .args([
            "--user",
            "--quiet",
            "--collect",
            "--service-type=exec",
            "--same-dir",
        ])
        .arg(format!("--unit={attempt}.service"))
        .arg("--property=Restart=no")
        .arg("--property=RuntimeMaxSec=120")
        .arg(format!(
            "--property=ExecStopPost={exe} record-exit {attempt}"
        ))
        .args([
            "crun",
            "--root",
            "states",
            "--systemd-cgroup",
            "run",
            "-b",
            ".",
            id,
        ])
        .kill_on_drop(true)
        .status()
        .await?;
    if !status.success() {
        return Err(Error::other(UNKNOWN));
    }
    Ok(())
}

fn recorded(attempt: &str) -> Result<Option<Value>> {
    let data = match fs::read(RESULT) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        other => other?,
    };
    let record: Value = serde_json::from_slice(&data)?;
    if record["attempt"] != attempt {
        return Err(Error::other("stale job result"));
    }
    Ok(Some(record))
}

async fn wait(attempt: &str) -> Result<Value> {
    // Subscribe before checking the result, including on recovery after
    // systemd has collected the unit. The result file is authoritative.
    let events = inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK)?;
    inotify::add_watch(&events, ".", WatchFlags::MOVED_TO | WatchFlags::CREATE)?;
    // SAFETY: AsyncFd exclusively owns the unmodified inotify file descriptor.
    let events = unsafe { AsyncFd::register(File::from(events)) }?;
    loop {
        if let Some(record) = recorded(attempt)? {
            return Ok(record);
        }
        let mut ready = events.readable().await?;
        if let Ok(read) = ready.try_io(|watch| watch.get_ref().read(&mut [0; 4096])) {
            read?;
        }
    }
}

pub(super) async fn run() -> Result<()> {
    let id = name()?;
    let attempt = if Path::new(CLAIM).try_exists()? {
        let attempt = claimed(&id)?;
        if recorded(&attempt)?.is_none() {
            // Absence of both unit and receipt includes the crash window
            // between fsync of the claim and dispatch. Never guess or retry.
            let state = timeout(
                super::DEADLINE,
                Command::new("systemctl")
                    .args(["--user", "show", "--property=LoadState", "--value"])
                    .arg(format!("{attempt}.service"))
                    .kill_on_drop(true)
                    .output(),
            )
            .await??;
            if (!state.status.success() || state.stdout != b"loaded\n")
                && recorded(&attempt)?.is_none()
            {
                return Err(Error::other(UNKNOWN));
            }
        }
        attempt
    } else {
        if Path::new(RESULT).try_exists()? {
            return Err(Error::other(UNKNOWN));
        }
        let mut nonce = [0; 16];
        File::open("/dev/urandom")?.read_exact(&mut nonce)?;
        let attempt = format!("{id}-{}", hex::encode(nonce));
        publish(Path::new(CLAIM), attempt.as_bytes())?;
        timeout(super::DEADLINE, dispatch(&id, &attempt)).await??;
        attempt
    };
    let record = timeout(Duration::from_secs(150), wait(&attempt))
        .await
        .map_err(|_| Error::other(UNKNOWN))??;
    println!("{record}");
    let code = record["exit_code"]
        .as_u64()
        .and_then(|n| u8::try_from(n).ok())
        .ok_or(Error::other(UNKNOWN))?;
    if code != 0 {
        std::process::exit(code.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_normal_exit_codes_and_fails_closed_on_ambiguous_status() {
        assert_eq!(exit_code("success", "exited", "0"), Some(0));
        assert_eq!(exit_code("exit-code", "exited", "42"), Some(42));
        assert_eq!(exit_code("exit-code", "exited", "255"), Some(255));
        assert_eq!(exit_code("exit-code", "exited", "256"), None);
        assert_eq!(exit_code("success", "exited", "1"), None);
        assert_eq!(exit_code("signal", "killed", "KILL"), None);
        assert_eq!(exit_code("timeout", "exited", "0"), None);
        assert_eq!(exit_code("", "", ""), None);
    }
}
