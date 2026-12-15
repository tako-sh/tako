use super::proxy::{HTTP_UPSTREAM, HTTPS_UPSTREAM};
use std::ffi::CString;
use std::os::fd::{FromRawFd, OwnedFd};
use std::process::Command;
use tokio::net::TcpListener;

const HTTP_SOCKET_NAME: &str = "http";
const HTTPS_SOCKET_NAME: &str = "https";
const LOOPBACK_ADDR: &str = "127.77.0.1";
const LOOPBACK_INTERFACE: &str = "lo0";
const DEV_PROXY_LABEL: &str = "sh.tako.dev-proxy";
const DEV_PROXY_PLIST_PATH: &str =
    "/Library/Application Support/Tako/launchd/sh.tako.dev-proxy.plist";
unsafe extern "C" {
    fn launch_activate_socket(
        name: *const libc::c_char,
        fds: *mut *mut libc::c_int,
        cnt: *mut libc::size_t,
    ) -> libc::c_int;
}

pub(super) fn listeners() -> Result<Vec<(TcpListener, &'static str)>, Box<dyn std::error::Error>> {
    let mut listeners = activated_listeners(HTTPS_SOCKET_NAME)?
        .into_iter()
        .map(|listener| (listener, HTTPS_UPSTREAM))
        .collect::<Vec<_>>();
    listeners.extend(
        activated_listeners(HTTP_SOCKET_NAME)?
            .into_iter()
            .map(|listener| (listener, HTTP_UPSTREAM)),
    );

    Ok(listeners)
}

pub(crate) fn bootstrap() -> Result<(), Box<dyn std::error::Error>> {
    ensure_running_as_root(unsafe { libc::geteuid() })?;
    ensure_loopback_alias()?;
    rebootstrap_proxy_launchd_job()?;
    Ok(())
}

fn activated_listeners(name: &str) -> Result<Vec<TcpListener>, Box<dyn std::error::Error>> {
    let name = CString::new(name)?;
    let mut fds = std::ptr::null_mut();
    let mut count = 0usize;
    let rc = unsafe { launch_activate_socket(name.as_ptr(), &mut fds, &mut count) };
    if rc != 0 {
        return Err(std::io::Error::from_raw_os_error(rc).into());
    }
    if fds.is_null() || count == 0 {
        return Err(format!(
            "launchd did not provide any sockets for {}",
            name.to_string_lossy()
        )
        .into());
    }

    let raw_fds = take_activated_socket_fds(fds, count);
    let mut listeners = Vec::with_capacity(raw_fds.len());
    for fd in raw_fds {
        let owned = unsafe { OwnedFd::from_raw_fd(fd) };
        let std_listener = std::net::TcpListener::from(owned);
        std_listener.set_nonblocking(true)?;
        listeners.push(TcpListener::from_std(std_listener)?);
    }
    Ok(listeners)
}

fn take_activated_socket_fds(fds: *mut libc::c_int, count: usize) -> Vec<libc::c_int> {
    unsafe {
        let slice = std::slice::from_raw_parts(fds, count);
        let raw_fds = slice.to_vec();
        libc::free(fds.cast());
        raw_fds
    }
}

fn ensure_loopback_alias() -> Result<(), Box<dyn std::error::Error>> {
    if loopback_alias_ready()? {
        return Ok(());
    }

    run_checked(
        Command::new("ifconfig").args(["lo0", "alias", LOOPBACK_ADDR, "up"]),
        "assigning Tako loopback alias",
    )
}

fn loopback_alias_ready() -> Result<bool, Box<dyn std::error::Error>> {
    let output = Command::new("ifconfig").arg(LOOPBACK_INTERFACE).output()?;
    if !output.status.success() {
        return Ok(false);
    }
    Ok(loopback_alias_present(
        &String::from_utf8_lossy(&output.stdout),
        LOOPBACK_ADDR,
    ))
}

fn loopback_alias_present(ifconfig_output: &str, ip: &str) -> bool {
    ifconfig_output.lines().any(|line| {
        let mut parts = line.split_whitespace();
        matches!(parts.next(), Some("inet")) && parts.next() == Some(ip)
    })
}

fn ensure_running_as_root(euid: u32) -> Result<(), Box<dyn std::error::Error>> {
    if euid == 0 {
        return Ok(());
    }
    Err("tako-dev-proxy bootstrap must run as root".into())
}

fn rebootstrap_proxy_launchd_job() -> Result<(), Box<dyn std::error::Error>> {
    let label = format!("system/{DEV_PROXY_LABEL}");
    let bootout = Command::new("launchctl")
        .args(["bootout", &label])
        .status()?;
    if !(bootout.success() || bootout.code() == Some(3)) {
        return Err("booting out dev proxy launchd service failed".into());
    }
    run_checked(
        Command::new("launchctl").args(["bootstrap", "system", DEV_PROXY_PLIST_PATH]),
        "bootstrapping dev proxy launchd service",
    )?;
    run_checked(
        Command::new("launchctl").args(["enable", &label]),
        "enabling dev proxy launchd service",
    )
}

fn run_checked(command: &mut Command, context: &str) -> Result<(), Box<dyn std::error::Error>> {
    let output = command.output()?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let detail = if !stderr.is_empty() {
        stderr
    } else if !stdout.is_empty() {
        stdout
    } else {
        format!("exit status {}", output.status)
    };
    Err(format!("{context} failed: {detail}").into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn socket_names_map_to_expected_upstreams() {
        assert_eq!(HTTP_SOCKET_NAME, "http");
        assert_eq!(HTTPS_SOCKET_NAME, "https");
        assert_eq!(HTTP_UPSTREAM, "127.0.0.1:47830");
        assert_eq!(HTTPS_UPSTREAM, "127.0.0.1:47831");
    }

    #[test]
    fn loopback_alias_present_matches_assigned_ipv4_lines() {
        assert!(loopback_alias_present(
            "lo0: flags=8049<UP,LOOPBACK,RUNNING,MULTICAST>\n\tinet 127.0.0.1 netmask 0xff000000\n\tinet 127.77.0.1 netmask 0xff000000 alias\n",
            "127.77.0.1",
        ));
        assert!(!loopback_alias_present(
            "lo0: flags=8049<UP,LOOPBACK,RUNNING,MULTICAST>\n\tinet 127.0.0.1 netmask 0xff000000\n",
            "127.77.0.1",
        ));
    }

    #[test]
    fn run_checked_failure_includes_stderr() {
        let err = run_checked(
            Command::new("sh").args(["-c", "echo boom >&2; exit 7"]),
            "demo command",
        )
        .expect_err("expected failing command");

        let text = err.to_string();
        assert!(text.contains("demo command failed"));
        assert!(text.contains("boom"));
    }

    #[test]
    fn ensure_running_as_root_reports_clear_error_for_non_root() {
        let err = ensure_running_as_root(501).expect_err("non-root should fail");
        assert!(err.to_string().contains("must run as root"));
    }

    #[test]
    fn ensure_running_as_root_accepts_root() {
        ensure_running_as_root(0).expect("root should succeed");
    }
}
