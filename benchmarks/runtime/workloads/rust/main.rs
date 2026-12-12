// Minimal Linux workload: one HTTP request per connection; measure with
// Connection: close on every client for consistent comparisons.
use std::env;
use std::io::{self, Read, Write};
use std::net::TcpListener;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixListener;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

static LISTENER: AtomicI32 = AtomicI32::new(-1);

unsafe extern "C" {
    fn signal(sig: i32, handler: extern "C" fn(i32)) -> usize;
    fn shutdown(fd: i32, how: i32) -> i32;
}

extern "C" fn stop(_: i32) {
    // Linux shutdown(2) wakes accept(2) without closing the current client.
    // SAFETY: shutdown is async-signal-safe. The listener stays owned by main.
    unsafe { shutdown(LISTENER.swap(-1, Ordering::Relaxed), 2) };
}

fn now() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos()
}

fn respond(mut connection: impl Read + Write, first: &mut bool) -> io::Result<()> {
    let mut headers = [0; 8192];
    let mut pos = 0;
    while !headers[..pos].windows(4).any(|w| w == b"\r\n\r\n") {
        let n = connection.read(&mut headers[pos..])?;
        if n == 0 {
            return Ok(());
        }
        pos += n;
    }
    if *first && headers.starts_with(b"GET ") {
        println!("{{\"first_request_ns\":{}}}", now());
        *first = false;
    }
    connection.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 2\r\nConnection: close\r\n\r\n")?;
    if !headers.starts_with(b"HEAD ") {
        connection.write_all(b"ok")?;
    }
    Ok(())
}

fn serve<S: Read + Write>(
    listener: &impl AsRawFd,
    accept: impl Fn() -> io::Result<S>,
) -> io::Result<()> {
    LISTENER.store(listener.as_raw_fd(), Ordering::Relaxed);
    for sig in [2, 15] {
        // SAFETY: stop has the correct C handler ABI and static lifetime.
        if unsafe { signal(sig, stop) } == usize::MAX {
            return Err(io::Error::last_os_error());
        }
    }
    println!("{{\"ready_ns\":{},\"pid\":{}}}", now(), std::process::id());
    let mut first = true;
    while LISTENER.load(Ordering::Relaxed) >= 0 {
        match accept() {
            Ok(stream) => {
                let _ = respond(stream, &mut first);
            }
            Err(_) if LISTENER.load(Ordering::Relaxed) < 0 => break,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn main() -> io::Result<()> {
    let timeout = Some(Duration::from_secs(5));
    if let Some(path) = env::var_os("LISTEN_UNIX").filter(|s| !s.is_empty()) {
        let listener = UnixListener::bind(&path)?;
        let result = serve(&listener, || {
            let stream = listener.accept()?.0;
            stream.set_read_timeout(timeout)?;
            Ok(stream)
        });
        std::fs::remove_file(path)?;
        result
    } else {
        let host = env::var("HOST").unwrap_or_else(|_| "0.0.0.0".into());
        let port = env::var("PORT").unwrap_or_else(|_| "3000".into());
        let listener = TcpListener::bind(format!("{host}:{port}"))?;
        serve(&listener, || {
            let stream = listener.accept()?.0;
            stream.set_read_timeout(timeout)?;
            Ok(stream)
        })
    }
}
