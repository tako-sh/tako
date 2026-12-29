//! Run real processes with the systemd activation and notification protocols.
//! No privileged ports, network enrollment or running systemd are needed.
#![cfg(target_os = "linux")]

use socket2::{Domain, Socket, Type};
use std::{
    fs,
    io::{Read, Write},
    net::{SocketAddr, TcpStream},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::{fs::symlink, net::UnixDatagram, process::CommandExt},
    },
    path::Path,
    process::{Child, Command},
    time::{Duration, Instant},
};

const SECOND: Duration = Duration::from_secs(1);

struct Process(Child);

impl Process {
    fn signal(&self, signal: i32) {
        // SAFETY: the child belongs to this test and has not been reaped.
        assert_eq!(unsafe { libc::kill(self.0.id() as i32, signal) }, 0);
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        // Include any handoff child in the process group.
        unsafe { libc::killpg(self.0.id() as i32, libc::SIGKILL) };
        let _ = self.0.wait();
    }
}

fn listeners(fds: &mut Vec<OwnedFd>) -> u16 {
    let mut port = 0;
    for (family, ip) in [(Domain::IPV4, "0.0.0.0"), (Domain::IPV6, "::")] {
        let socket = Socket::new(family, Type::STREAM, None).unwrap();
        if family == Domain::IPV6 {
            socket.set_only_v6(true).unwrap();
        }
        socket
            .bind(&SocketAddr::new(ip.parse().unwrap(), port).into())
            .unwrap();
        socket.listen(32).unwrap();
        port = socket.local_addr().unwrap().as_socket().unwrap().port();
        // Keep sources above the activation range even with concurrent tests.
        let fd = unsafe { libc::fcntl(socket.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 10) };
        assert!(fd >= 10);
        fds.push(unsafe { OwnedFd::from_raw_fd(fd) });
    }
    port
}

fn notification(socket: &UnixDatagram, expected: &str) -> String {
    let deadline = Instant::now() + 15 * SECOND;
    let mut buf = [0; 512];
    loop {
        socket
            .set_read_timeout(Some(deadline.saturating_duration_since(Instant::now())))
            .unwrap();
        let n = socket
            .recv(&mut buf)
            .unwrap_or_else(|e| panic!("waiting for {expected}: {e}"));
        let line = std::str::from_utf8(&buf[..n]).unwrap();
        if line.starts_with(expected) {
            return line.into();
        }
    }
}

fn begin_request(port: u16) -> TcpStream {
    let mut client = TcpStream::connect(("127.0.0.1", port)).unwrap();
    client.set_read_timeout(Some(3 * SECOND)).unwrap();
    client
        .write_all(b"GET / HTTP/1.1\r\nHost: test.localhost\r\n")
        .unwrap();
    client
}

fn redirect(port: u16) {
    finish_request(begin_request(port));
}

fn finish_request(mut client: TcpStream) {
    client.write_all(b"Connection: close\r\n\r\n").unwrap();
    let mut status = [0; 12];
    client.read_exact(&mut status).unwrap();
    assert_eq!(&status, b"HTTP/1.1 307");
}

fn common(cmd: &mut Command, data: &Path, notify: &str, http: u16, https: u16) {
    cmd.process_group(0)
        .arg("--data-dir")
        .arg(data)
        .args([
            "--http-port",
            &http.to_string(),
            "--https-port",
            &https.to_string(),
            "--metrics-port",
            "0",
        ])
        .env("NOTIFY_SOCKET", data.join(notify))
        .env("WATCHDOG_USEC", "300000")
        .env_remove("WATCHDOG_PID");
}

#[test]
fn activation_agent_loss_watchdog_and_readiness_gated_proxy_handoff() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path();
    let agent_events = UnixDatagram::bind(data.join("agent.notify")).unwrap();
    let proxy_events = UnixDatagram::bind(data.join("proxy.notify")).unwrap();
    let mut fds = Vec::new();
    let http = listeners(&mut fds);
    let https = listeners(&mut fds);
    let start_agent = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_tako-agent"));
        common(&mut cmd, data, "agent.notify", http, https);
        cmd.arg("--no-acme")
            .arg("--socket")
            .arg(data.join("management.sock"));
        let child = Process(cmd.spawn().unwrap());
        notification(&agent_events, "READY=1");
        child
    };
    let agent = start_agent();
    let executable = data.join("proxy");
    symlink(env!("CARGO_BIN_EXE_tako-proxy"), &executable).unwrap();
    let mut cmd = Command::new("/bin/sh");
    cmd.args(["-c", r#"export LISTEN_PID=$$; exec "$@""#, "activate"])
        .arg(&executable)
        .env("LISTEN_FDS", fds.len().to_string());
    common(&mut cmd, data, "proxy.notify", http, https);
    // SAFETY: only async-signal-safe dup2 in the child before exec.
    unsafe {
        cmd.pre_exec(move || {
            for (index, fd) in fds.iter().enumerate() {
                if libc::dup2(fd.as_raw_fd(), 3 + index as i32) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    let mut proxy = Process(cmd.spawn().unwrap());
    notification(&proxy_events, "READY=1");
    redirect(http);
    notification(&agent_events, "WATCHDOG=1");
    agent.signal(libc::SIGSTOP);
    std::thread::sleep(SECOND / 3);
    // Drain any heartbeat queued just before the stop.
    agent_events.set_read_timeout(Some(SECOND / 2)).unwrap();
    let stopped = Instant::now();
    while agent_events.recv(&mut [0; 256]).is_ok() {
        assert!(
            stopped.elapsed() < 3 * SECOND,
            "agent continued heartbeating"
        );
    }
    notification(&proxy_events, "WATCHDOG=1");
    redirect(http);
    drop(agent);
    std::thread::sleep(SECOND / 2);
    redirect(http);
    let _agent = start_agent();
    redirect(http);

    fs::remove_file(&executable).unwrap();
    symlink("/bin/false", &executable).unwrap();
    proxy.signal(libc::SIGHUP);
    std::thread::sleep(SECOND / 2);
    assert!(proxy.0.try_wait().unwrap().is_none());
    redirect(http);

    fs::remove_file(&executable).unwrap();
    symlink(env!("CARGO_BIN_EXE_tako-proxy"), &executable).unwrap();
    // This socket is connected before the replacement exists. Complete
    // its headers after takeover, then make a fresh connection as well.
    let inflight = begin_request(http);
    redirect(http);
    proxy.signal(libc::SIGHUP);
    let handoff = notification(&proxy_events, "MAINPID=");
    let (pid, ready) = handoff.split_once('\n').unwrap();
    assert_eq!(ready, "READY=1");
    let pid = pid
        .strip_prefix("MAINPID=")
        .unwrap()
        .parse::<u32>()
        .unwrap();
    assert_ne!(pid, proxy.0.id());
    assert!(pid > 1);
    finish_request(inflight);
    redirect(http);
}
