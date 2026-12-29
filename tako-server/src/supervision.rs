//! systemd notifications. Run heartbeat futures on the executor they monitor.
use std::{
    env, io,
    os::unix::{
        ffi::OsStrExt,
        net::{SocketAddr, UnixDatagram},
    },
    time::Duration,
};

pub(crate) fn notify(message: &str) -> io::Result<()> {
    let Some(path) = env::var_os("NOTIFY_SOCKET") else {
        return Ok(());
    };
    #[cfg(target_os = "linux")]
    let address = {
        use std::os::linux::net::SocketAddrExt;
        match path.as_bytes().strip_prefix(b"@") {
            Some(name) => SocketAddr::from_abstract_name(name)?,
            None => SocketAddr::from_pathname(path)?,
        }
    };
    #[cfg(not(target_os = "linux"))]
    let address = SocketAddr::from_pathname(path)?;
    let socket = UnixDatagram::unbound()?;
    socket.set_nonblocking(true)?;
    socket.send_to_addr(message.as_bytes(), &address)?;
    Ok(())
}

fn interval(pid: Option<&str>, micros: &str) -> Option<Duration> {
    if let Some(pid) = pid
        && pid.parse::<u32>().ok()? != std::process::id()
    {
        return None;
    }
    let micros = micros.parse::<u64>().ok()?;
    (micros >= 2).then(|| Duration::from_micros(micros / 2))
}

pub(crate) fn watchdog() {
    let Some(period) = env::var("WATCHDOG_USEC")
        .ok()
        .and_then(|v| interval(env::var("WATCHDOG_PID").ok().as_deref(), &v))
    else {
        return;
    };
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(period).await;
            if let Err(error) = notify("WATCHDOG=1") {
                tracing::warn!(%error, "systemd watchdog notification failed");
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn watchdog_obeys_the_supervised_pid_and_deadline() {
        assert_eq!(interval(None, "0"), None);
        assert_eq!(interval(Some("bogus"), "100"), None);
        assert_eq!(interval(Some("0"), "100"), None);
        assert_eq!(
            interval(Some(&std::process::id().to_string()), "30000000"),
            Some(Duration::from_secs(15))
        );
    }
}
